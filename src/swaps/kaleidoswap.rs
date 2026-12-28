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

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::lock::Mutex as AsyncMutex;

use bitcoin::secp256k1::{schnorr, PublicKey};
pub use secp256k1_musig::musig;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::kaleido::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions, MakerAttribution};
use crate::network::esplora::{EsploraBitcoinClient, EsploraLiquidClient, DEFAULT_SIGNET_NODE};
use crate::network::{BitcoinChain, Chain as ChainKind, Currency, LiquidChain, Network};
use crate::swaps::boltz::{
    partner_fee_part, recovery_identity, BoltzApiClientV2, CreateReverseRequest,
    CreateReverseResponse, CreateSubmarineRequest, CreateSubmarineResponse,
    GetReversePairsResponse, GetSubmarinePairsResponse, PairMinerFees, ReversePair, SubmarinePair,
};
use crate::swaps::fees::{BTC_TX_SIZES, LIQUID_TX_SIZES};
pub use crate::swaps::signing::MusigSession;
use crate::swaps::signing::{self, MusigNonces, SpendSigner};
use crate::swaps::{BtcLikeTransaction, ChainClient, SpendParams, SwapScript, TransactionOptions};
use crate::util::fees::Fee;
use crate::util::secrets::{Preimage, SwapMasterKey};
use crate::util::{sleep, unix_now};

// ---------------------------------------------------------------------------
// Assets and amounts

/// The layer an asset lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Bitcoin,
    Lightning,
    Liquid,
    Arkade,
    Spark,
}

/// What a swap pays or receives, and where it lives. Naming the layer is
/// what makes a wrong-network destination a local error instead of an
/// unrecoverable payout.
///
/// On the wire an asset is `<layer>:<asset>`: `lightning:BTC`, `liquid:USDT`,
/// `bitcoin:rgb:<contract>`, `spark:<token>`. RGB contracts and Spark tokens
/// are named by id, so a new asset is data, not a new variant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Asset {
    BtcOnchain,
    BtcLightning,
    BtcLiquid,
    UsdtLiquid,
    BtcArkade,
    BtcSpark,
    /// An RGB asset on Bitcoin L1. `contract_id` is the full `rgb:…` id.
    RgbOnchain {
        contract_id: String,
    },
    /// An RGB asset over RGB Lightning channels.
    RgbLightning {
        contract_id: String,
    },
    /// A token on Spark, by its `btkn…` identifier.
    SparkToken {
        token_id: String,
    },
}

impl Asset {
    pub fn layer(&self) -> Layer {
        match self {
            Asset::BtcOnchain | Asset::RgbOnchain { .. } => Layer::Bitcoin,
            Asset::BtcLightning | Asset::RgbLightning { .. } => Layer::Lightning,
            Asset::BtcLiquid | Asset::UsdtLiquid => Layer::Liquid,
            Asset::BtcArkade => Layer::Arkade,
            Asset::BtcSpark | Asset::SparkToken { .. } => Layer::Spark,
        }
    }

    /// The settlement-layer code KaleidoSwap's market API and wallet-engine
    /// use (`BTC_LN`, `RGB_L1`, …).
    pub fn code(&self) -> &'static str {
        match self {
            Asset::BtcOnchain => "BTC_L1",
            Asset::BtcLightning => "BTC_LN",
            Asset::BtcLiquid => "BTC_LIQUID",
            Asset::UsdtLiquid => "LIQUID_ASSET",
            Asset::BtcArkade => "BTC_ARKADE",
            Asset::BtcSpark => "BTC_SPARK",
            Asset::RgbOnchain { .. } => "RGB_L1",
            Asset::RgbLightning { .. } => "RGB_LN",
            Asset::SparkToken { .. } => "SPARK_SPARK",
        }
    }

    /// The maker's Boltz `/v2` catalogue symbol, on the routes this layer
    /// creates swaps for.
    fn boltz_symbol(&self) -> Result<&'static str, SwapError> {
        match self {
            Asset::BtcOnchain | Asset::BtcLightning => Ok("BTC"),
            Asset::BtcLiquid => Ok("L-BTC"),
            other => Err(SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!("{other} is not started by this layer"),
            )),
        }
    }
}

impl fmt::Display for Asset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Asset::BtcOnchain => f.write_str("bitcoin:BTC"),
            Asset::BtcLightning => f.write_str("lightning:BTC"),
            Asset::BtcLiquid => f.write_str("liquid:BTC"),
            Asset::UsdtLiquid => f.write_str("liquid:USDT"),
            Asset::BtcArkade => f.write_str("arkade:BTC"),
            Asset::BtcSpark => f.write_str("spark:BTC"),
            Asset::RgbOnchain { contract_id } => write!(f, "bitcoin:{contract_id}"),
            Asset::RgbLightning { contract_id } => write!(f, "lightning:{contract_id}"),
            Asset::SparkToken { token_id } => write!(f, "spark:{token_id}"),
        }
    }
}

impl std::str::FromStr for Asset {
    type Err = SwapError;
    fn from_str(s: &str) -> Result<Self, SwapError> {
        let unknown = || {
            SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!(
                    "unknown asset {s}; expected <layer>:<asset>, such as lightning:BTC, \
                     bitcoin:BTC, liquid:BTC, liquid:USDT, arkade:BTC, spark:BTC, \
                     bitcoin:rgb:<contract> or spark:<token>"
                ),
            )
        };
        let (layer, asset) = s.split_once(':').ok_or_else(unknown)?;
        let id_ok = |id: &str| !id.is_empty() && !id.contains(char::is_whitespace);
        let rgb = |id: &str| id.strip_prefix("rgb:").is_some_and(id_ok);
        Ok(match (layer, asset) {
            ("bitcoin", "BTC") => Asset::BtcOnchain,
            ("lightning", "BTC") => Asset::BtcLightning,
            ("liquid", "BTC") => Asset::BtcLiquid,
            ("liquid", "USDT") => Asset::UsdtLiquid,
            ("arkade", "BTC") => Asset::BtcArkade,
            ("spark", "BTC") => Asset::BtcSpark,
            ("bitcoin", id) if rgb(id) => Asset::RgbOnchain {
                contract_id: id.to_string(),
            },
            ("lightning", id) if rgb(id) => Asset::RgbLightning {
                contract_id: id.to_string(),
            },
            ("spark", id) if id_ok(id) => Asset::SparkToken {
                token_id: id.to_string(),
            },
            _ => return Err(unknown()),
        })
    }
}

impl Serialize for Asset {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Asset {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse()
            .map_err(|e: SwapError| serde::de::Error::custom(e.message))
    }
}

// ---------------------------------------------------------------------------
// Errors

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SwapErrorCode {
    InvalidAmount,
    AmountOutOfLimits,
    PairUnavailable,
    QuoteExpired,
    WrongNetworkAddress,
    InvalidDestination,
    RefundAddressRequired,
    LockupMismatch,
    MakerUnreachable,
    MakerRejected,
    SwapExpired,
    SwapFailed,
    SwapNotFound,
    StoreFailed,
    Aborted,
    ChainUnreachable,
    /// The BOLT11 a swap to Lightning would pay has expired.
    InvoiceExpired,
    /// A claim or refund would pay more of the lockup in fees than
    /// [`FeePolicy::max_fee_percent`] allows. Nothing was signed; the spend
    /// is tried again on the next tick.
    FeeTooHigh,
}

/// Every failure crosses this boundary coded; the engine's errors are mapped here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapError {
    pub code: SwapErrorCode,
    pub message: String,
    pub swap_id: Option<String>,
}

impl SwapError {
    pub fn new(code: SwapErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            swap_id: None,
        }
    }

    pub fn for_swap(code: SwapErrorCode, message: impl Into<String>, swap_id: &str) -> Self {
        Self {
            code,
            message: message.into(),
            swap_id: Some(swap_id.to_string()),
        }
    }

    /// The engine's error onto a code. A 4xx from the maker is a rejection,
    /// anything else on the HTTP path is unreachability.
    pub fn from_core(error: Error, swap_id: Option<&str>) -> Self {
        if let Error::Signer(signer) = error {
            let SwapError {
                code,
                message,
                swap_id: own_id,
            } = *signer;
            return Self {
                code,
                message: format!("signer: {message}"),
                swap_id: swap_id.map(str::to_string).or(own_id),
            };
        }
        let code = match &error {
            Error::HTTPStatusNotSuccess(status, _) if status.is_client_error() => {
                SwapErrorCode::MakerRejected
            }
            Error::HTTPStatusNotSuccess(..)
            | Error::HTTP(_)
            | Error::HTTPResponseBodyInvalid(..) => SwapErrorCode::MakerUnreachable,
            _ => SwapErrorCode::SwapFailed,
        };
        Self {
            code,
            message: format!("{error:?}"),
            swap_id: swap_id.map(str::to_string),
        }
    }
}

impl fmt::Display for SwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.swap_id {
            Some(id) => write!(f, "{:?} ({id}): {}", self.code, self.message),
            None => write!(f, "{:?}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for SwapError {}

// ---------------------------------------------------------------------------
// Quote

/// What fixes a quote's size. `Pay` and `Receive` are atomic units of that
/// side's asset; `Invoice` is the BOLT11 a swap to Lightning pays, and its
/// amount is the `receive` amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Amount {
    Pay(u64),
    Receive(u64),
    Invoice(String),
}

/// Both sides are the caller's to name; the protocol follows from them and
/// is reported on the [`Quote`], never inferred from an address or invoice.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteRequest {
    /// What you pay, and where it lives.
    pub pay: Asset,
    /// What you receive, and where it lives.
    pub receive: Asset,
    pub amount: Amount,
}

/// The wire a quote rides on. Informational; the caller never picks one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    BoltzSubmarine,
    BoltzReverse,
    ArkadeRfq,
    PayThrough,
}

/// What a quote charges, in the pay side's smallest unit.
/// `from_amount − to_amount = maker + partner + miner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fees {
    /// The maker's own service fee.
    pub maker: u64,
    pub miner: u64,
    /// The partner fee: what the partner whose `kld_` key the client carries
    /// charges on top of the maker's price. `0` without a key, or for a
    /// partner that sets none.
    #[serde(default)]
    pub partner: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub min: u64,
    pub max: u64,
}

/// What holds the maker to a quote's terms. Carried verbatim into `start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteBinding {
    pub pair_hash: String,
    pub invoice: Option<String>,
    pub zero_conf_limit: u64,
    /// The quote fixed `to_amount`: `start` asks the maker to deliver
    /// exactly that, and never to invoice more than `from_amount` for it.
    #[serde(default)]
    pub exact_receive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    pub protocol: Protocol,
    #[serde(rename = "from")]
    pub from_asset: Asset,
    #[serde(rename = "to")]
    pub to_asset: Asset,
    pub from_amount: u64,
    pub to_amount: u64,
    pub fees: Fees,
    pub limits: Limits,
    /// Unix seconds. Accepting after this is a new quote, not this one.
    pub expires_at: u64,
    pub binding: QuoteBinding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteRefusalReason {
    PairUnavailable,
    AmountBelowMin,
    AmountAboveMax,
    NoLiquidity,
    MakerPaused,
}

/// The maker's answer when it will not trade. A value, not an error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    #[serde(rename = "from")]
    pub from_asset: Asset,
    #[serde(rename = "to")]
    pub to_asset: Asset,
    pub reason: QuoteRefusalReason,
    pub limits: Option<Limits>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum QuoteAnswer {
    Quote(Quote),
    Refusal(Refusal),
}

impl QuoteAnswer {
    pub fn quote(self) -> Result<Quote, Refusal> {
        match self {
            QuoteAnswer::Quote(q) => Ok(q),
            QuoteAnswer::Refusal(r) => Err(r),
        }
    }
}

// ---------------------------------------------------------------------------
// Start

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartOptions {
    /// Where the `to` asset lands: an address on its chain. Validated against
    /// `to` and the network before anything is sent. Omitted when the quote
    /// was priced against an invoice — that invoice is the destination.
    pub destination: Option<String>,
    /// Where a refund lands if the swap unwinds. Required when `from` is an
    /// on-chain asset; ignored for Lightning, which refunds by not settling.
    pub refund_address: Option<String>,
}

// ---------------------------------------------------------------------------
// Swap lifecycle

/// One state machine over every protocol. The engine's per-protocol statuses
/// (`transaction.confirmed`, `invoice.settled`, …) map onto these; the raw one
/// stays readable on [`SwapRecord::raw_status`].
///
/// ```text
///   created ─▶ awaiting_funding ─▶ funded ─▶ locked ─▶ claiming ─▶ settled
///                                               │
///                                               ├─▶ refundable ─▶ refunding ─▶ refunded
///                                               └─▶ failed
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapPhase {
    Created,
    AwaitingFunding,
    Funded,
    Locked,
    Claiming,
    Settled,
    Refundable,
    Refunding,
    Refunded,
    Failed,
}

impl SwapPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            SwapPhase::Settled | SwapPhase::Refunded | SwapPhase::Failed
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SwapPhase::Created => "created",
            SwapPhase::AwaitingFunding => "awaiting_funding",
            SwapPhase::Funded => "funded",
            SwapPhase::Locked => "locked",
            SwapPhase::Claiming => "claiming",
            SwapPhase::Settled => "settled",
            SwapPhase::Refundable => "refundable",
            SwapPhase::Refunding => "refunding",
            SwapPhase::Refunded => "refunded",
            SwapPhase::Failed => "failed",
        }
    }
}

/// The maker's create response, as the engine parsed it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "kebab-case")]
pub enum CreateResponse {
    BoltzReverse(CreateReverseResponse),
    BoltzSubmarine(CreateSubmarineResponse),
}

/// Everything a swap needs to finish or unwind. Never logged: `response`
/// carries `swap_auth`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapState {
    pub swap_index: u64,
    pub response: CreateResponse,
    pub destination: String,
    pub refund_address: Option<String>,
    /// Set once the claim's broadcast is known to have reached the chain.
    pub claim_txid: Option<String>,
    /// Set once the refund's broadcast is known to have reached the chain.
    pub refund_txid: Option<String>,
    /// A claim signed and saved before its broadcast. A broadcast that the
    /// process does not live to record is finished from this on the next
    /// tick instead of signing a second spend of the same lockup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_claim: Option<SignedTx>,
    /// A refund signed and saved before its broadcast, as `pending_claim`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_refund: Option<SignedTx>,
    /// Set, and saved, before the preimage can first leave: with a request
    /// for the maker's signature or with a claim's broadcast. From then on the claim is followed by what
    /// the chain shows until it confirms, whatever the maker reports.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claim_started: bool,
    /// Whether a lockup from us was ever seen — decides `failed` vs
    /// `refundable` on expiry.
    #[serde(default)]
    pub funded_seen: bool,
    /// The largest lockup the maker accepts unconfirmed, read from the
    /// maker's pair terms when `start` created the swap. `None` on records
    /// written before the limit was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_conf_limit: Option<u64>,
    /// The rate, in sat/vB, the last claim was signed at, or, until one is
    /// signed, the rate the first attempt passed the fee cap with. A claim
    /// already under way is never signed below it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_fee_rate: Option<f64>,
    /// 32 random bytes, hex, drawn by `start` for a reverse swap and mixed
    /// into the signer's preimage for `swap_index` (see [`swap_preimage`]),
    /// so that the preimage depends on more than the index. `None` on
    /// submarine swaps and on reverse records written before it was kept,
    /// whose preimage is the signer's as is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preimage_salt: Option<String>,
}

/// Domain of the tagged hash that mixes [`SwapState::preimage_salt`] into a
/// reverse swap's preimage.
const PREIMAGE_SALT_DOMAIN: &[u8] = b"kaleidoswap/reverse-preimage/v1";

/// The preimage a swap on `index` uses: the signer's, mixed with `salt` when
/// the record has one.
async fn swap_preimage(
    signer: &dyn SwapSigner,
    index: u64,
    salt: Option<&str>,
) -> Result<Preimage, SwapError> {
    let base = signer.derive_preimage(index).await?;
    let Some(salt) = salt else {
        return Ok(base);
    };
    let salt = <[u8; 32] as bitcoin::hex::FromHex>::from_hex(salt).map_err(|e| {
        SwapError::new(
            SwapErrorCode::StoreFailed,
            format!("the record's preimage salt is unreadable: {e}"),
        )
    })?;
    base.mixed_with(PREIMAGE_SALT_DOMAIN, &salt)
        .map_err(|e| SwapError::from_core(e, None))
}

/// A claim or refund this layer signed: what it broadcasts, and what it
/// rebroadcasts or looks up if it cannot tell whether the broadcast landed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedTx {
    pub txid: String,
    /// The consensus-encoded transaction.
    pub hex: String,
}

/// What [`SwapFlows::lockup_spender`] finds spending a swap's lockup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockupSpender {
    pub txid: String,
    /// Whether it pays the swap's destination (reverse) or refund address
    /// (submarine).
    pub pays_swap: bool,
}

/// What became of the outputs at a swap's lockup address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockupOutputs {
    /// Some output is spent by nothing, in a block or in the mempool.
    pub left: bool,
    /// Some output is spent by a transaction that does not pay this swap: on
    /// a submarine swap, the maker's claim.
    pub taken: bool,
}

/// `Network` as the lowercase names every binding uses (`"signet"`), read
/// back from either spelling.
mod network_name {
    use super::Network;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(network: &Network, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(match network {
            Network::Mainnet => "mainnet",
            Network::Testnet => "testnet",
            Network::Signet => "signet",
            Network::Regtest => "regtest",
        })
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Network, D::Error> {
        let name = String::deserialize(d)?;
        match name.to_lowercase().as_str() {
            "mainnet" => Ok(Network::Mainnet),
            "testnet" => Ok(Network::Testnet),
            "signet" => Ok(Network::Signet),
            "regtest" => Ok(Network::Regtest),
            other => Err(serde::de::Error::custom(format!("unknown network {other}"))),
        }
    }
}

/// What the store holds. Serialize it verbatim; nothing in it needs
/// interpretation by the caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapRecord {
    pub id: String,
    pub protocol: Protocol,
    #[serde(with = "network_name")]
    pub network: Network,
    pub maker_url: String,
    #[serde(rename = "from")]
    pub from_asset: Asset,
    #[serde(rename = "to")]
    pub to_asset: Asset,
    pub phase: SwapPhase,
    /// The protocol's own status string, for logs and support.
    pub raw_status: String,
    /// Unix seconds.
    pub created_at: u64,
    pub updated_at: u64,
    pub state: SwapState,
}

/// What the caller acts on. Only `invoice` and `funding_address` are ever
/// needed; the rest is for showing the user where things stand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapAction {
    /// Pay this to fund a swap from Lightning.
    pub invoice: Option<String>,
    /// Send exactly `funding_amount` here to fund a swap from an on-chain asset.
    pub funding_address: Option<String>,
    pub funding_amount: Option<u64>,
    /// The maker's BIP21 URI for the same funding: set only when it names
    /// exactly `funding_address` and `funding_amount` and nothing a wallet
    /// could pay instead, such as a `lightning` parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bip21: Option<String>,
    /// The largest lockup the maker accepts unconfirmed. Zero means the
    /// maker waits for a confirmation before acting; `None` that the limit
    /// is not known.
    pub zero_conf_limit: Option<u64>,
}

impl SwapRecord {
    pub fn action(&self) -> SwapAction {
        match &self.state.response {
            CreateResponse::BoltzReverse(r) => SwapAction {
                invoice: r.invoice.clone(),
                ..Default::default()
            },
            CreateResponse::BoltzSubmarine(r) => SwapAction {
                funding_address: Some(r.address.clone()),
                funding_amount: Some(r.expected_amount),
                bip21: checked_bip21(&self.from_asset, self.network, r),
                zero_conf_limit: if r.accept_zero_conf {
                    self.state.zero_conf_limit
                } else {
                    Some(0)
                },
                ..Default::default()
            },
        }
    }
}

/// `value`, a BIP21 `amount` in BTC, in satoshis. More than eight decimals,
/// a sign or an exponent is not an amount.
fn btc_decimal_to_sat(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty())
        || !digits(whole)
        || !digits(fraction)
        || fraction.len() > 8
    {
        return None;
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let fraction: u64 = format!("{fraction:0<8}").parse().ok()?;
    whole.checked_mul(100_000_000)?.checked_add(fraction)
}

/// The maker's BIP21 for a submarine lockup, when every part of it is one
/// this layer verified: the scheme of the funding chain, the lockup address
/// `verify_lockup` rebuilt, the exact lockup amount and, on Liquid, L-BTC.
/// Labels and messages pass; any other parameter, or any parameter given
/// twice, withholds the URI, since a wallet may act on it instead of the
/// address.
fn checked_bip21(from: &Asset, network: Network, r: &CreateSubmarineResponse) -> Option<String> {
    let uri = r.bip21.trim();
    let (scheme, rest) = uri.split_once(':')?;
    let scheme_ok = match from {
        Asset::BtcOnchain => scheme.eq_ignore_ascii_case("bitcoin"),
        Asset::BtcLiquid => {
            scheme.eq_ignore_ascii_case("liquidnetwork")
                || scheme.eq_ignore_ascii_case("liquidtestnet")
        }
        _ => false,
    };
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    if !scheme_ok || address != r.address {
        return None;
    }
    let mut amount_ok = false;
    let mut seen: Vec<String> = vec![];
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = key.to_ascii_lowercase();
        // A parameter given twice is read differently by different wallets.
        if seen.contains(&key) {
            return None;
        }
        seen.push(key.clone());
        match key.as_str() {
            "amount" => amount_ok = btc_decimal_to_sat(value) == Some(r.expected_amount),
            "assetid" if *from == Asset::BtcLiquid => {
                let lbtc = LiquidChain::from(network).bitcoin().to_string();
                if !value.eq_ignore_ascii_case(&lbtc) {
                    return None;
                }
            }
            "label" | "message" => {}
            _ => return None,
        }
    }
    amount_ok.then(|| uri.to_string())
}

// ---------------------------------------------------------------------------
// Injected dependencies

/// Where the SDK keeps everything a swap needs to finish or unwind after a
/// restart. Every write lands before the irreversible step it precedes.
#[macros::async_trait]
pub trait SwapStore: Send + Sync {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError>;
    /// Stores a new record exactly once. Returns `false` without changing the
    /// existing record when its id is already present. The check and write
    /// must be one atomic operation for every caller sharing the store.
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError>;
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError>;
    async fn list(&self) -> Result<Vec<SwapRecord>, SwapError>;
    /// Hands out the next BIP85 child index, exactly once. An index reused is
    /// claim and refund material reused, so this has to be atomic for the store.
    async fn next_index(&self) -> Result<u64, SwapError>;
}

/// Holds the per-swap keys, one per store index, and signs with them. The
/// SDK asks for public keys, preimages and signatures, never for a secret key,
/// so an implementation can keep its keys in a hardware wallet, an enclave or
/// a remote service. [`MnemonicSigner`] is the in-memory implementation.
///
/// A signer sees a sighash, not the transaction behind it: what it signs is
/// what the SDK host built, so it trusts that host as much as it would a
/// wallet asking it to sign.
///
/// The cooperative claim and refund are MuSig2 key-path spends with the maker.
/// Their secret nonce stays with the signer: `musig_nonce` generates and keeps
/// it, and `musig_partial_sign` spends it on one partial signature and forgets
/// it. A signer must never sign twice with one nonce, and must never accept a
/// nonce from outside: either reveals the key.
#[macros::async_trait]
pub trait SwapSigner: Send + Sync {
    /// The public key of swap `index`.
    async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError>;
    /// The preimage of swap `index`. A reverse swap uses it mixed with random
    /// bytes kept on the swap's record ([`SwapState::preimage_salt`]); the
    /// SHA-256 of the result goes into the swap, and the result itself is
    /// revealed only by the claim.
    async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError>;
    /// A BIP340 signature by the untweaked key of swap `index` over a Taproot
    /// script-path sighash: the claim or refund when the maker does not
    /// cooperate.
    async fn sign_schnorr(
        &self,
        index: u64,
        sighash: [u8; 32],
    ) -> Result<schnorr::Signature, SwapError>;
    /// Starts a cooperative key-path signature: generates and keeps a fresh
    /// secret nonce for `session` and returns its public nonce.
    async fn musig_nonce(
        &self,
        index: u64,
        session: &MusigSession,
    ) -> Result<musig::PublicNonce, SwapError>;
    /// Finishes it: signs `session` with the secret nonce behind `our_nonce`
    /// and the maker's `their_nonce`, then forgets the secret nonce. A nonce
    /// this signer did not hand out, or already used, is an error.
    async fn musig_partial_sign(
        &self,
        index: u64,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, SwapError>;
}

/// One swap's key, as the claim and refund builders see it.
struct IndexedSigner<'a> {
    signer: &'a dyn SwapSigner,
    index: u64,
    pubkey: PublicKey,
}

impl<'a> IndexedSigner<'a> {
    async fn new(signer: &'a dyn SwapSigner, index: u64) -> Result<Self, SwapError> {
        let pubkey = signer.public_key(index).await?;
        Ok(Self {
            signer,
            index,
            pubkey,
        })
    }
}

fn signer_error(e: SwapError) -> Error {
    Error::Signer(Box::new(e))
}

#[macros::async_trait]
impl SpendSigner for IndexedSigner<'_> {
    fn public_key(&self) -> PublicKey {
        self.pubkey
    }
    async fn sign_schnorr(&self, sighash: [u8; 32]) -> Result<schnorr::Signature, Error> {
        self.signer
            .sign_schnorr(self.index, sighash)
            .await
            .map_err(signer_error)
    }
    async fn musig_nonce(&self, session: &MusigSession) -> Result<musig::PublicNonce, Error> {
        self.signer
            .musig_nonce(self.index, session)
            .await
            .map_err(signer_error)
    }
    async fn musig_partial_sign(
        &self,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, Error> {
        self.signer
            .musig_partial_sign(self.index, session, our_nonce, their_nonce)
            .await
            .map_err(signer_error)
    }
}

/// The maker, as this layer needs it. Implemented by [`BoltzApiClientV2`];
/// tests implement it in memory.
#[macros::async_trait]
pub trait MakerApi: Send + Sync {
    async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error>;
    async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error>;
    async fn create_reverse(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error>;
    async fn create_submarine(
        &self,
        req: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error>;
    async fn swap_status(&self, id: &str) -> Result<String, Error>;
    /// What the maker last answered in
    /// [`ATTRIBUTION_HEADER`](crate::kaleido::ATTRIBUTION_HEADER). `None`
    /// by default, for a maker seam that does not track it.
    fn last_attribution(&self) -> Option<MakerAttribution> {
        None
    }
}

#[macros::async_trait]
impl MakerApi for BoltzApiClientV2 {
    async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
        self.get_reverse_pairs().await
    }
    async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
        self.get_submarine_pairs().await
    }
    async fn create_reverse(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error> {
        self.post_reverse_req(req).await
    }
    async fn create_submarine(
        &self,
        req: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error> {
        self.post_swap_req(req).await
    }
    async fn swap_status(&self, id: &str) -> Result<String, Error> {
        Ok(self.get_swap(id).await?.status)
    }
    fn last_attribution(&self) -> Option<MakerAttribution> {
        BoltzApiClientV2::last_attribution(self)
    }
}

/// One attempt to build a claim.
pub struct ClaimAttempt<'a> {
    pub fee_sat_per_vb: f64,
    preimage_out: std::sync::atomic::AtomicBool,
    /// The swap that records that its preimage is leaving.
    swap: Option<&'a Swap>,
}

impl ClaimAttempt<'_> {
    /// Whether the preimage may have left this device, now or on an earlier
    /// attempt. Holding a claim back near the timeout then protects nothing.
    pub fn preimage_out(&self) -> bool {
        self.preimage_out.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// To be called right before the preimage is sent anywhere, and to stop
    /// it when it fails: the record says so before it happens.
    pub async fn before_reveal(&self) -> Result<(), Error> {
        if let Some(swap) = self.swap {
            swap.persist(|r| {
                r.state.claim_started = true;
                r.state.claim_fee_rate.get_or_insert(self.fee_sat_per_vb);
            })
            .await
            .map_err(signer_error)?;
        }
        self.preimage_out
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// Tells the attempt that the preimage is about to leave: a claim asks for a
/// nonce only to send it to the maker along with the preimage.
struct ClaimSigner<'a> {
    signer: &'a dyn SpendSigner,
    attempt: &'a ClaimAttempt<'a>,
}

#[macros::async_trait]
impl SpendSigner for ClaimSigner<'_> {
    fn public_key(&self) -> PublicKey {
        self.signer.public_key()
    }
    async fn sign_schnorr(&self, sighash: [u8; 32]) -> Result<schnorr::Signature, Error> {
        self.signer.sign_schnorr(sighash).await
    }
    async fn musig_nonce(&self, session: &MusigSession) -> Result<musig::PublicNonce, Error> {
        let nonce = self.signer.musig_nonce(session).await?;
        self.attempt.before_reveal().await?;
        Ok(nonce)
    }
    async fn musig_partial_sign(
        &self,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, Error> {
        self.signer
            .musig_partial_sign(session, our_nonce, their_nonce)
            .await
    }
}

/// The on-chain steps, as a seam. [`DefaultFlows`] builds and broadcasts
/// through [`SwapScript`]; tests replace it so nothing here needs a chain.
#[macros::async_trait]
pub trait SwapFlows: Send + Sync {
    /// Checks the maker's create response against what we asked for and
    /// against our own key: the lockup tree and address, the hashlock
    /// against `preimage`, and for a reverse swap the invoice's payment hash
    /// and network. Runs before anything is persisted or funded.
    fn verify_lockup(
        &self,
        record: &SwapRecord,
        pubkey: &PublicKey,
        preimage: &Preimage,
    ) -> Result<(), Error>;
    /// Fee rates in sat/vB by confirmation target in blocks, from the
    /// trusted chain client of the chain the swap's lockup lives on.
    async fn fee_estimates(&self, record: &SwapRecord) -> Result<BTreeMap<u32, f64>, Error>;
    /// Builds the claim of a reverse swap's lockup to its destination as
    /// `attempt` says and has `signer` sign it. Broadcasts nothing: the
    /// caller saves it first.
    async fn sign_claim(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        preimage: &Preimage,
        attempt: &ClaimAttempt<'_>,
    ) -> Result<SignedTx, Error>;
    /// Builds the refund of a submarine swap's lockup to its refund address
    /// at `fee_sat_per_vb` and has `signer` sign it. Broadcasts nothing: the
    /// caller saves it first.
    async fn sign_refund(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        fee_sat_per_vb: f64,
    ) -> Result<SignedTx, Error>;
    /// Broadcasts a transaction `sign_claim` or `sign_refund` produced.
    async fn broadcast(&self, record: &SwapRecord, tx: &SignedTx) -> Result<(), Error>;
    /// Whether the chain client has `tx`, in the mempool or in a block.
    async fn tx_seen(&self, record: &SwapRecord, tx: &SignedTx) -> Result<bool, Error>;
    /// The transaction that spends the swap's lockup, when the chain has
    /// one, and whether it pays this swap's own output: the destination of a
    /// claim, the refund address of a refund.
    async fn lockup_spender(&self, record: &SwapRecord) -> Result<Option<LockupSpender>, Error>;
    /// Whether anything is left at the swap's lockup address, which can hold
    /// more than one deposit, and whether another party took any of it.
    async fn lockup_outputs(&self, record: &SwapRecord) -> Result<LockupOutputs, Error>;
    /// The tip of the chain the swap's lockup lives on, from the trusted
    /// chain client, never the maker's `/chain/heights`.
    async fn lockup_tip_height(&self, record: &SwapRecord) -> Result<u32, Error>;
    /// Whether `txid`, a claim or refund this layer broadcast, is in a block.
    async fn tx_confirmed(&self, record: &SwapRecord, txid: &str) -> Result<bool, Error>;
    /// Whether an unspent output pays the swap's lockup address. This, not
    /// whether a status poll happened to see the funding, decides that an
    /// expired submarine swap has something to refund.
    async fn lockup_unspent(&self, record: &SwapRecord) -> Result<bool, Error>;
}

/// A [`SwapSigner`] over a [`SwapMasterKey`] held in memory.
pub struct MnemonicSigner {
    master: SwapMasterKey,
    nonces: MusigNonces,
}

impl MnemonicSigner {
    pub fn new(master: SwapMasterKey) -> Self {
        Self {
            master,
            nonces: MusigNonces::new(),
        }
    }

    fn keys(&self, index: u64) -> Result<bitcoin::secp256k1::Keypair, SwapError> {
        self.master
            .derive_swapkey(index)
            .map_err(|e| SwapError::from_core(e, None))
    }

    pub fn from_swap_mnemonic(
        mnemonic: &str,
        passphrase: Option<&str>,
        network: Network,
    ) -> Result<Self, SwapError> {
        let master = SwapMasterKey::from_mnemonic(mnemonic, passphrase, network)
            .map_err(|e| SwapError::from_core(e, None))?;
        Ok(Self::new(master))
    }
}

#[macros::async_trait]
impl SwapSigner for MnemonicSigner {
    async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError> {
        Ok(self.keys(index)?.public_key())
    }
    async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError> {
        Ok(Preimage::from_swap_key(&self.keys(index)?))
    }
    async fn sign_schnorr(
        &self,
        index: u64,
        sighash: [u8; 32],
    ) -> Result<schnorr::Signature, SwapError> {
        Ok(signing::sign_schnorr(&self.keys(index)?, sighash))
    }
    async fn musig_nonce(
        &self,
        index: u64,
        session: &MusigSession,
    ) -> Result<musig::PublicNonce, SwapError> {
        self.nonces
            .generate(&self.keys(index)?, session)
            .map_err(|e| SwapError::from_core(e, None))
    }
    async fn musig_partial_sign(
        &self,
        index: u64,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, SwapError> {
        self.nonces
            .sign(&self.keys(index)?, session, our_nonce, their_nonce)
            .map_err(|e| SwapError::from_core(e, None))
    }
}

/// In-memory store — tests and throwaway scripts. Nothing survives the process.
#[derive(Default)]
pub struct MemoryStore {
    inner: std::sync::Mutex<(std::collections::BTreeMap<String, SwapRecord>, u64)>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[macros::async_trait]
impl SwapStore for MemoryStore {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError> {
        Ok(self.inner.lock().unwrap().0.get(id).cloned())
    }
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError> {
        use std::collections::btree_map::Entry;

        match self.inner.lock().unwrap().0.entry(record.id.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(record.clone());
                Ok(true)
            }
            Entry::Occupied(_) => Ok(false),
        }
    }
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError> {
        self.inner
            .lock()
            .unwrap()
            .0
            .insert(record.id.clone(), record.clone());
        Ok(())
    }
    async fn list(&self) -> Result<Vec<SwapRecord>, SwapError> {
        Ok(self.inner.lock().unwrap().0.values().cloned().collect())
    }
    async fn next_index(&self) -> Result<u64, SwapError> {
        let mut guard = self.inner.lock().unwrap();
        let index = guard.1;
        guard.1 += 1;
        Ok(index)
    }
}

/// A [`SwapStore`] over a directory: one JSON file per swap plus `index`
/// for the BIP85 counter, and a `taken-<n>` marker per index handed out.
/// A new record links a complete staged file only if its name is absent;
/// updates go through a rename so a crash mid-write leaves the previous file,
/// never a torn one. Files are owner-readable only because records carry
/// `swap_auth`. An index is handed out by creating its marker exclusively, so
/// instances and processes sharing the directory never get the same one.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub struct FileStore {
    dir: std::path::PathBuf,
    index_lock: std::sync::Mutex<()>,
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
static STORE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
impl FileStore {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            index_lock: std::sync::Mutex::new(()),
        }
    }

    fn store_err(e: impl fmt::Display) -> SwapError {
        SwapError::new(SwapErrorCode::StoreFailed, e.to_string())
    }

    fn file(&self, name: &str) -> Result<std::path::PathBuf, SwapError> {
        if !is_plain_id(name.trim_end_matches(".json")) {
            return Err(Self::store_err(format!(
                "refusing to use {name} as a file name"
            )));
        }
        Ok(self.dir.join(name))
    }

    fn write(&self, name: &str, body: &str) -> Result<(), SwapError> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir).map_err(Self::store_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        let target = self.file(name)?;
        // Unique per call and created exclusively, so two writes of one record
        // never share a temporary file.
        let seq = STORE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!("{name}.{}.{seq}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp).map_err(Self::store_err)?;
        f.write_all(body.as_bytes()).map_err(Self::store_err)?;
        f.sync_all().map_err(Self::store_err)?;
        std::fs::rename(&tmp, &target).map_err(Self::store_err)
    }

    /// Links a complete staged file into place only when `name` is absent.
    fn write_new(&self, name: &str, body: &str) -> Result<bool, SwapError> {
        use std::io::Write;

        std::fs::create_dir_all(&self.dir).map_err(Self::store_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        let target = self.file(name)?;
        let seq = STORE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!("{name}.{}.{seq}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(Self::store_err)?;
        if let Err(error) = file
            .write_all(body.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(Self::store_err(error));
        }
        drop(file);

        let result = match std::fs::hard_link(&tmp, &target) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(Self::store_err(error)),
        };
        // The target, when created, is the same fully synced inode. Failure to
        // remove its staging name does not change the create result.
        let _ = std::fs::remove_file(&tmp);
        result
    }

    fn read(&self, name: &str) -> Result<Option<String>, SwapError> {
        match std::fs::read_to_string(self.file(name)?) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Self::store_err(e)),
        }
    }

    /// Creates `index` marker exclusively: `false` when it already exists.
    fn take(&self, index: u64) -> Result<bool, SwapError> {
        std::fs::create_dir_all(&self.dir).map_err(Self::store_err)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(self.file(&format!("taken-{index}"))?) {
            Ok(f) => {
                f.sync_all().map_err(Self::store_err)?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(Self::store_err(e)),
        }
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[macros::async_trait]
impl SwapStore for FileStore {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError> {
        match self.read(&format!("{id}.json"))? {
            Some(body) => serde_json::from_str(&body)
                .map(Some)
                .map_err(Self::store_err),
            None => Ok(None),
        }
    }
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError> {
        let body = serde_json::to_string_pretty(record).map_err(Self::store_err)?;
        self.write_new(&format!("{}.json", record.id), &body)
    }
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError> {
        let body = serde_json::to_string_pretty(record).map_err(Self::store_err)?;
        self.write(&format!("{}.json", record.id), &body)
    }
    async fn list(&self) -> Result<Vec<SwapRecord>, SwapError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Self::store_err(e)),
        };
        let mut records = vec![];
        for entry in entries {
            let path = entry.map_err(Self::store_err)?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let body = std::fs::read_to_string(&path).map_err(Self::store_err)?;
            records.push(serde_json::from_str(&body).map_err(Self::store_err)?);
        }
        Ok(records)
    }
    async fn next_index(&self) -> Result<u64, SwapError> {
        let _guard = self.index_lock.lock().unwrap();
        let mut next: u64 = match self.read("index")? {
            Some(s) => s.trim().parse().map_err(Self::store_err)?,
            None => 0,
        };
        // An index is taken by creating its marker exclusively, which only
        // one caller can do, whichever instance or process it runs in. The
        // counter is only where the search starts.
        while !self.take(next)? {
            next = next
                .checked_add(1)
                .ok_or_else(|| Self::store_err("index space exhausted"))?;
        }
        self.write("index", &(next + 1).to_string())?;
        Ok(next)
    }
}

// ---------------------------------------------------------------------------
// Construction

pub struct KaleidoSwapOptions {
    pub network: Network,
    pub store: Arc<dyn SwapStore>,
    pub signer: Arc<dyn SwapSigner>,
    /// The maker's `/v2` base URL. Must use HTTPS, except for a loopback HTTP
    /// development endpoint. Defaults per network exactly as
    /// [`BoltzApiClientV2::default`] does.
    pub maker_url: Option<String>,
    /// The partner's `kld_` key, a public identifier to build into the app.
    /// Sent to the maker, and only to the maker, on every pair-card read and
    /// every create, so quotes are priced from the partner's own card — the
    /// partner fee shows as [`Fees::partner`] — and the swaps are attributed
    /// to the partner. `None` quotes the public price and attributes nothing.
    pub api_key: Option<ApiKey>,
    pub bitcoin_esplora_url: Option<String>,
    pub liquid_esplora_url: Option<String>,
    /// How often a swap in flight is asked for its status. Default 2 s.
    pub poll_interval: Option<Duration>,
    /// A fixed fee rate for the claims and refunds this layer signs, on
    /// either chain. When set, no estimate is read; the rate is raised to the
    /// floor of the chain a spend is on and held to the same caps as an
    /// estimate. A rate below the lower of the two floors is refused.
    /// Default: estimated, see [`FeePolicy`].
    pub fee_sat_per_vb: Option<f64>,
    /// How claims and refunds are priced when `fee_sat_per_vb` is not set.
    pub fee_policy: Option<FeePolicy>,
    /// How long a quote may be held before `start` refuses it. Pair terms are
    /// bound by hash, so this guards staleness, not price. Default 10 minutes.
    pub quote_ttl: Option<Duration>,
    /// Timeout of every request to the maker. Default 30 s.
    pub maker_timeout: Option<Duration>,
    /// Blocks a reverse swap's lockup must have left before its timeout for
    /// `start` to hand out the invoice. Default: twice the claim path's
    /// safety margin, 12 on Bitcoin and 120 on Liquid.
    pub reverse_timeout_headroom: Option<ReverseTimeoutHeadroom>,
}

/// Per-chain overrides of the headroom `start` requires of a reverse swap's
/// lockup timeout, in blocks. A chain left `None` keeps its default. A value
/// below one and a half times the claim path's safety margin
/// ([`crate::swaps::ClaimPolicy`]: 6 on Bitcoin, 60 on Liquid), so 9 and 90, is
/// raised to it: the claim path refuses a claim within the margin of the
/// timeout, and the lockup needs time to confirm before that.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReverseTimeoutHeadroom {
    pub bitcoin_blocks: Option<u32>,
    pub liquid_blocks: Option<u32>,
}

/// How the claims and refunds this layer signs are priced. Every field left
/// `None` keeps its default.
///
/// The rate is read from the chain client's `GET /fee-estimates` when the
/// spend is about to be signed, for `target_blocks`, and held between the
/// chain's floor and ceiling. A chain client that answers with no usable
/// estimate (a regtest Esplora answers `{}`) gets the floor. One that cannot
/// be read signs nothing: the spend fails with `ChainUnreachable` and is
/// tried again on the next tick, since the broadcast goes through the same
/// chain client.
///
/// Before a claim or refund is built, its fee at that rate is checked
/// against the lockup it spends: over `max_fee_percent` the spend fails with
/// `FeeTooHigh` and is tried again on the next tick. For a claim this check
/// runs before anything that could hand the preimage to the maker. The cap
/// prices a spend at the larger of the sizes it can have, so a spend that
/// takes the script path is covered.
///
/// A claim already under way, which may have handed the preimage out, is
/// always signed: at the higher of the rate it was last signed at and the
/// current estimate (the recorded rate if no estimate can be read,
/// the ceiling if none was recorded), held under 50% of the lockup, or
/// `max_fee_percent` if higher, and never below the floor. On Bitcoin, an
/// unconfirmed claim is replaced under the same limit once the estimate
/// rises over 10% above its rate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeePolicy {
    /// The confirmation target the estimate is read for, in blocks. An
    /// Esplora answers a fixed set of targets; the nearest one at or below
    /// this is used, the smallest it has when none is. Default 2.
    pub target_blocks: Option<u32>,
    /// The lowest rate signed on Bitcoin, in sat/vB. Default 1.
    pub bitcoin_min_sat_per_vb: Option<f64>,
    /// The highest rate signed on Bitcoin, in sat/vB. Default 500.
    pub bitcoin_max_sat_per_vb: Option<f64>,
    /// The lowest rate signed on Liquid, in sat/vB. Default 0.1.
    pub liquid_min_sat_per_vb: Option<f64>,
    /// The highest rate signed on Liquid, in sat/vB. Default 1.
    pub liquid_max_sat_per_vb: Option<f64>,
    /// The largest share of the lockup amount a claim or refund may pay in
    /// fees, in percent, at the largest size such a spend can have.
    /// Default 10.
    pub max_fee_percent: Option<f64>,
}

/// [`FeePolicy`] and the fixed rate, checked and with defaults filled in.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FeeRules {
    fixed: Option<f64>,
    target_blocks: u32,
    bitcoin: (f64, f64),
    liquid: (f64, f64),
    max_fee_percent: f64,
}

impl FeeRules {
    fn new(fixed: Option<f64>, policy: Option<FeePolicy>) -> Result<Self, SwapError> {
        let policy = policy.unwrap_or_default();
        let invalid = |message: String| SwapError::new(SwapErrorCode::InvalidAmount, message);
        let rate = |name: &str, value: Option<f64>, default: f64| match value {
            None => Ok(default),
            Some(r) if r.is_finite() && r > 0.0 => Ok(r),
            Some(r) => Err(invalid(format!(
                "{name} must be positive and finite, not {r}"
            ))),
        };
        let bounds = |chain: &str, min, max, defaults: (f64, f64)| {
            let min = rate(&format!("{chain}MinSatPerVb"), min, defaults.0)?;
            let max = rate(&format!("{chain}MaxSatPerVb"), max, defaults.1)?;
            if min > max {
                return Err(invalid(format!(
                    "{chain}MinSatPerVb ({min}) is above {chain}MaxSatPerVb ({max})"
                )));
            }
            Ok((min, max))
        };
        let target_blocks = match policy.target_blocks {
            Some(0) => return Err(invalid("targetBlocks must be at least 1".into())),
            target => target.unwrap_or(2),
        };
        let max_fee_percent = rate("maxFeePercent", policy.max_fee_percent, 10.0)?;
        if max_fee_percent > 100.0 {
            return Err(invalid(format!(
                "maxFeePercent must be at most 100, not {max_fee_percent}"
            )));
        }
        let bitcoin = bounds(
            "bitcoin",
            policy.bitcoin_min_sat_per_vb,
            policy.bitcoin_max_sat_per_vb,
            (1.0, 500.0),
        )?;
        let liquid = bounds(
            "liquid",
            policy.liquid_min_sat_per_vb,
            policy.liquid_max_sat_per_vb,
            (0.1, 1.0),
        )?;
        let fixed = match fixed {
            Some(r) => {
                let r = rate("feeSatPerVb", Some(r), r)?;
                let floor = bitcoin.0.min(liquid.0);
                if r < floor {
                    return Err(invalid(format!(
                        "feeSatPerVb ({r}) is below the lowest floor of the two chains ({floor})"
                    )));
                }
                Some(r)
            }
            None => None,
        };
        Ok(Self {
            fixed,
            target_blocks,
            bitcoin,
            liquid,
            max_fee_percent,
        })
    }

    /// The chain's floor and ceiling.
    fn bounds(&self, liquid: bool) -> (f64, f64) {
        if liquid {
            self.liquid
        } else {
            self.bitcoin
        }
    }

    /// The rate for a spend on `liquid` or Bitcoin from the chain's
    /// estimates: the target's, or the nearest below it, held between the
    /// chain's floor and ceiling. No estimate at all gives the floor.
    fn rate_from(&self, estimates: &BTreeMap<u32, f64>, liquid: bool) -> f64 {
        let (min, max) = self.bounds(liquid);
        estimates
            .range(..=self.target_blocks)
            .next_back()
            .or_else(|| estimates.iter().next())
            .map(|(_, rate)| *rate)
            .filter(|rate| rate.is_finite())
            .unwrap_or(min)
            .clamp(min, max)
    }
}

/// The fee cap a claim already under way is held to, in percent of the
/// lockup, unless [`FeePolicy::max_fee_percent`] is higher.
const UNDER_WAY_CLAIM_MAX_FEE_PERCENT: f64 = 50.0;

/// How far the current rate must be above the one an unconfirmed claim was
/// signed at before it is replaced.
const CLAIM_BUMP_TRIGGER: f64 = 1.1;

/// The lowest rate a claim signed at `rate` is replaced at. A replacement
/// must pay more in all, plus 1 sat/vB for its own size, and a cooperative
/// one is up to a quarter smaller than the script-path claim it replaces.
fn replacement_rate(rate: f64) -> f64 {
    rate * 1.3 + 1.0
}

/// The virtual size a claim or refund is priced at for the fee cap, checked
/// before it is built: the larger of the sizes a spend of the lockup can
/// have, so a spend that takes the script path is covered.
fn spend_vsize(liquid: bool) -> u64 {
    let sizes = if liquid {
        LIQUID_TX_SIZES
    } else {
        BTC_TX_SIZES
    };
    sizes.reverse_claim.max(sizes.normal_claim)
}

/// What a swap's lockup holds: the amount a claim or refund spends.
fn lockup_amount(record: &SwapRecord) -> u64 {
    match &record.state.response {
        CreateResponse::BoltzReverse(r) => r.onchain_amount,
        CreateResponse::BoltzSubmarine(r) => r.expected_amount,
    }
}

pub(crate) struct Env {
    network: Network,
    maker_url: String,
    maker: Arc<dyn MakerApi>,
    store: Arc<dyn SwapStore>,
    signer: Arc<dyn SwapSigner>,
    flows: Arc<dyn SwapFlows>,
    poll_interval: Duration,
    quote_ttl: Duration,
    reverse_timeout_headroom: ReverseTimeoutHeadroom,
    fee_rules: FeeRules,
    /// One lock per swap id, shared by every handle this instance gives out
    /// on that id. Held only by live handles: an entry whose handles are all
    /// gone is dropped the next time a lock is handed out.
    swap_locks: std::sync::Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl Env {
    /// The lock every handle on swap `id` shares, so a tick or a refund on
    /// one waits for any other in flight on the same swap.
    fn swap_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.swap_locks.lock().unwrap();
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(id.to_string(), Arc::downgrade(&lock));
        lock
    }

    /// Confines stored records to the maker origin and network this instance
    /// can safely query and settle on.
    fn validate_record(
        &self,
        record: &SwapRecord,
        expected_id: Option<&str>,
    ) -> Result<(), SwapError> {
        if let Some(expected_id) = expected_id {
            if expected_id != record.id {
                return Err(SwapError::for_swap(
                    SwapErrorCode::StoreFailed,
                    "the store returned a record under a different id",
                    expected_id,
                ));
            }
        }
        let same_maker = match (
            recovery_identity(&record.maker_url),
            recovery_identity(&self.maker_url),
        ) {
            (Some(stored), Some(configured)) => stored == configured,
            _ => false,
        };
        if record.network != self.network || !same_maker {
            return Err(SwapError::for_swap(
                SwapErrorCode::StoreFailed,
                "the stored swap belongs to a different maker origin or network",
                &record.id,
            ));
        }
        Ok(())
    }
}

/// The default chain endpoints per network. Signet settles on Mutinynet, so
/// chain access must too. Blockstream's liquidtestnet Esplora rate-limits
/// UTXO lookups; `liquid.network` serves the same chain.
fn default_chain_urls(network: Network) -> Option<(&'static str, &'static str)> {
    match network {
        Network::Signet => Some((
            DEFAULT_SIGNET_NODE,
            "https://liquid.network/liquidtestnet/api",
        )),
        Network::Regtest => Some(("http://localhost:3002", "http://localhost:3003")),
        _ => None,
    }
}

/// [`SwapFlows`] over [`SwapScript`] and Esplora chain access.
pub struct DefaultFlows {
    api: Arc<BoltzApiClientV2>,
    chain: ChainClient,
    bitcoin: EsploraBitcoinClient,
    liquid: EsploraLiquidClient,
}

impl DefaultFlows {
    pub fn new(
        api: Arc<BoltzApiClientV2>,
        bitcoin: EsploraBitcoinClient,
        liquid: EsploraLiquidClient,
    ) -> Self {
        Self {
            api,
            chain: ChainClient::new()
                .with_bitcoin(bitcoin.clone())
                .with_liquid(liquid.clone()),
            bitcoin,
            liquid,
        }
    }

    fn chain_kind(record: &SwapRecord) -> ChainKind {
        let on_chain = match record.protocol {
            Protocol::BoltzReverse => &record.to_asset,
            _ => &record.from_asset,
        };
        match on_chain.layer() {
            Layer::Liquid => ChainKind::Liquid(LiquidChain::from(record.network)),
            _ => ChainKind::Bitcoin(BitcoinChain::from(record.network)),
        }
    }

    fn script(record: &SwapRecord, pubkey: &PublicKey) -> Result<SwapScript, Error> {
        let pubkey = bitcoin::PublicKey::new(*pubkey);
        match &record.state.response {
            CreateResponse::BoltzReverse(r) => {
                SwapScript::reverse_from_swap_resp(Self::chain_kind(record), r, pubkey)
            }
            CreateResponse::BoltzSubmarine(r) => {
                SwapScript::submarine_from_swap_resp(Self::chain_kind(record), r, pubkey)
            }
        }
    }

    fn signed(tx: &BtcLikeTransaction) -> SignedTx {
        match tx {
            BtcLikeTransaction::Bitcoin(tx) => SignedTx {
                txid: tx.compute_txid().to_string(),
                hex: bitcoin::consensus::encode::serialize_hex(tx),
            },
            BtcLikeTransaction::Liquid(tx) => SignedTx {
                txid: tx.txid().to_string(),
                hex: elements::encode::serialize_hex(tx),
            },
        }
    }

    fn swap_auth(record: &SwapRecord) -> Option<String> {
        match &record.state.response {
            CreateResponse::BoltzReverse(r) => r.swap_auth.clone(),
            CreateResponse::BoltzSubmarine(r) => r.swap_auth.clone(),
        }
    }

    /// Whether a refund may take the script path after the cooperative one
    /// failed with `cooperative_error`. Before the timelock matures a
    /// script-path refund cannot confirm, and once saved it would be
    /// rebroadcast in place of a cooperative one; the answer then is a
    /// retryable error, so the next attempt asks the maker again.
    async fn script_refund_open(
        &self,
        record: &SwapRecord,
        cooperative_error: &Error,
    ) -> Result<(), Error> {
        let CreateResponse::BoltzSubmarine(r) = &record.state.response else {
            return Ok(());
        };
        let tip = u64::from(self.lockup_tip_height(record).await?);
        if refund_timelock_matured(tip, r.timeout_block_height) {
            return Ok(());
        }
        Err(Error::Locktime(format!(
            "cooperative refund failed ({cooperative_error}); the script path opens at height {}, the chain is at {tip}",
            r.timeout_block_height
        )))
    }

    fn params<'a>(
        &'a self,
        record: &SwapRecord,
        output_address: String,
        fee_sat_per_vb: f64,
        cooperative: bool,
    ) -> SpendParams<'a> {
        let mut options = TransactionOptions::default().with_cooperative(cooperative);
        if let Some(auth) = Self::swap_auth(record) {
            options = options.with_swap_auth(auth);
        }
        SpendParams {
            output_address,
            fee: Fee::Relative(fee_sat_per_vb),
            swap_id: record.id.clone(),
            chain_client: &self.chain,
            boltz_api: &self.api,
            options: Some(options),
        }
    }

    /// The transactions that spend the lockup, each with whether it pays this
    /// swap's own output.
    async fn lockup_spends(
        &self,
        record: &SwapRecord,
    ) -> Result<Vec<(crate::network::esplora::AddressSpend, bool)>, Error> {
        let lockup = match &record.state.response {
            CreateResponse::BoltzReverse(r) => r.lockup_address.as_str(),
            CreateResponse::BoltzSubmarine(r) => r.address.as_str(),
        };
        let payout = match record.protocol {
            Protocol::BoltzReverse => Some(record.state.destination.as_str()),
            _ => record.state.refund_address.as_deref(),
        };
        let bad = |what: &str, e: &dyn fmt::Display| Error::Generic(format!("{what}: {e}"));
        let (spends, payout_script) = match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                let parse = |a: &str| {
                    a.parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
                        .map(|a| a.assume_checked())
                        .map_err(|e| bad(a, &e))
                };
                let script = payout
                    .map(|a| parse(a).map(|a| a.script_pubkey().to_hex_string()))
                    .transpose()?;
                (
                    self.bitcoin.spends_of_address(&parse(lockup)?).await?,
                    script,
                )
            }
            ChainKind::Liquid(_) => {
                use elements::hex::DisplayHex;
                let parse = |a: &str| a.parse::<elements::Address>().map_err(|e| bad(a, &e));
                let script = payout
                    .map(|a| parse(a).map(|a| a.script_pubkey().as_bytes().to_lower_hex_string()))
                    .transpose()?;
                (
                    self.liquid.spends_of_address(&parse(lockup)?).await?,
                    script,
                )
            }
        };
        let pays = |spend: &crate::network::esplora::AddressSpend| {
            payout_script
                .as_ref()
                .is_some_and(|script| pays_only(&spend.output_scripts, script))
        };
        Ok(spends
            .into_iter()
            .map(|spend| {
                let pays = pays(&spend);
                (spend, pays)
            })
            .collect())
    }

    /// The outputs at the lockup address no confirmed transaction spends, as
    /// txid and index.
    async fn lockup_utxos(&self, record: &SwapRecord) -> Result<Vec<(String, u32)>, Error> {
        let missing = |chain: &str| Error::Generic(format!("no {chain} chain client configured"));
        let address = match &record.state.response {
            CreateResponse::BoltzReverse(r) => r.lockup_address.as_str(),
            CreateResponse::BoltzSubmarine(r) => r.address.as_str(),
        };
        let bad_address =
            |e: &dyn fmt::Display| Error::Generic(format!("lockup address {address}: {e}"));
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                // `verify_lockup` rebuilt this address from our own key
                // before the record was persisted.
                let address = address
                    .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
                    .map_err(|e| bad_address(&e))?
                    .assume_checked();
                let client = self
                    .chain
                    .bitcoin_client()
                    .ok_or_else(|| missing("Bitcoin"))?;
                let utxos = client.get_address_utxos(&address).await?;
                Ok(utxos
                    .into_iter()
                    .map(|(o, _)| (o.txid.to_string(), o.vout))
                    .collect())
            }
            ChainKind::Liquid(_) => {
                let address: elements::Address = address.parse().map_err(|e| bad_address(&e))?;
                let client = self
                    .chain
                    .liquid_client()
                    .ok_or_else(|| missing("Liquid"))?;
                let utxos = client.get_address_utxos(&address).await?;
                Ok(utxos
                    .into_iter()
                    .map(|(o, _)| (o.txid.to_string(), o.vout))
                    .collect())
            }
        }
    }
}

#[macros::async_trait]
impl SwapFlows for DefaultFlows {
    fn verify_lockup(
        &self,
        record: &SwapRecord,
        pubkey: &PublicKey,
        preimage: &Preimage,
    ) -> Result<(), Error> {
        Self::script(record, pubkey)?;
        let pubkey = bitcoin::PublicKey::new(*pubkey);
        let chain = Self::chain_kind(record);
        let on_chain = match record.protocol {
            Protocol::BoltzReverse => &record.to_asset,
            _ => &record.from_asset,
        };
        let currency = Some(match on_chain {
            Asset::BtcLiquid => Currency::LBtc,
            _ => Currency::Btc,
        });
        match &record.state.response {
            CreateResponse::BoltzReverse(r) => {
                // The invoice is paid from Lightning on this network; the
                // HTLC lives on the destination chain.
                let source = ChainKind::Bitcoin(BitcoinChain::from(record.network));
                r.validate_with_source_and_asset_context(
                    preimage, &pubkey, source, chain, currency, None,
                )
            }
            CreateResponse::BoltzSubmarine(r) => r.validate_with_currency_and_asset_context(
                &record.state.destination,
                &pubkey,
                chain,
                currency,
                None,
            ),
        }
    }

    async fn fee_estimates(&self, record: &SwapRecord) -> Result<BTreeMap<u32, f64>, Error> {
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => self.bitcoin.fee_estimates().await,
            ChainKind::Liquid(_) => self.liquid.fee_estimates().await,
        }
    }

    async fn sign_claim(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        preimage: &Preimage,
        attempt: &ClaimAttempt<'_>,
    ) -> Result<SignedTx, Error> {
        let script = Self::script(record, &signer.public_key())?;
        let signer = &ClaimSigner { signer, attempt };
        let params = |cooperative| {
            let mut params = self.params(
                record,
                record.state.destination.clone(),
                attempt.fee_sat_per_vb,
                cooperative,
            );
            if attempt.preimage_out() {
                params.options = params.options.map(TransactionOptions::with_preimage_out);
            }
            params
        };
        // Cooperative first. The script path needs nothing from the maker and
        // is always available, so any failure of the cooperative claim falls
        // back to it rather than leave a claimable lockup behind.
        let tx = match script
            .construct_claim_with_signer(preimage, params(true), signer)
            .await
        {
            Ok(tx) => tx,
            Err(_) => {
                script
                    .construct_claim_with_signer(preimage, params(false), signer)
                    .await?
            }
        };
        Ok(Self::signed(&tx))
    }

    async fn sign_refund(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        fee_sat_per_vb: f64,
    ) -> Result<SignedTx, Error> {
        let Some(address) = record.state.refund_address.clone() else {
            return Err(Error::Generic(
                "no refund address was recorded for this swap".into(),
            ));
        };
        let script = Self::script(record, &signer.public_key())?;
        // Cooperative first, the maker co-signing so there is no timelock to
        // wait out; when it will not, the script path is always available once
        // the timelock has matured, so fall back to it rather than leave the
        // lockup behind.
        let cooperative_error = match script
            .construct_refund_with_signer(
                self.params(record, address.clone(), fee_sat_per_vb, true),
                signer,
            )
            .await
        {
            Ok(tx) => return Ok(Self::signed(&tx)),
            Err(e) => e,
        };
        log::warn!(
            "Cooperative refund of swap {} failed: {cooperative_error}",
            record.id
        );
        self.script_refund_open(record, &cooperative_error).await?;
        let tx = script
            .construct_refund_with_signer(
                self.params(record, address, fee_sat_per_vb, false),
                signer,
            )
            .await?;
        Ok(Self::signed(&tx))
    }

    async fn broadcast(&self, record: &SwapRecord, tx: &SignedTx) -> Result<(), Error> {
        let tx = BtcLikeTransaction::from_hex(Self::chain_kind(record), &tx.hex)?;
        self.chain.broadcast_tx(&tx).await.map(|_| ())
    }

    async fn tx_seen(&self, record: &SwapRecord, tx: &SignedTx) -> Result<bool, Error> {
        let bad_txid = |e: &dyn fmt::Display| Error::Generic(format!("txid {}: {e}", tx.txid));
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                let txid: bitcoin::Txid = tx.txid.parse().map_err(|e| bad_txid(&e))?;
                self.bitcoin.has_tx(&txid).await
            }
            ChainKind::Liquid(_) => {
                let txid: elements::Txid = tx.txid.parse().map_err(|e| bad_txid(&e))?;
                self.liquid.has_tx(&txid).await
            }
        }
    }

    async fn lockup_spender(&self, record: &SwapRecord) -> Result<Option<LockupSpender>, Error> {
        // Two spends can both be listed while one is still in the mempool;
        // one that pays this swap is the one to report.
        let spends = self.lockup_spends(record).await?;
        let spender = spends
            .iter()
            .find(|(_, pays)| *pays)
            .or_else(|| spends.first());
        Ok(spender.map(|(spend, pays_swap)| LockupSpender {
            txid: spend.txid.clone(),
            pays_swap: *pays_swap,
        }))
    }

    async fn lockup_outputs(&self, record: &SwapRecord) -> Result<LockupOutputs, Error> {
        // Outputs first: one spent in between then counts as spent.
        let outputs = self.lockup_utxos(record).await?;
        let spends = self.lockup_spends(record).await?;
        Ok(LockupOutputs {
            left: outputs.iter().any(|output| {
                !spends
                    .iter()
                    .any(|(spend, _)| spend.inputs.contains(output))
            }),
            taken: spends.iter().any(|(_, pays)| !pays),
        })
    }

    async fn lockup_tip_height(&self, record: &SwapRecord) -> Result<u32, Error> {
        let missing = |chain: &str| Error::Generic(format!("no {chain} chain client configured"));
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                self.chain
                    .bitcoin_client()
                    .ok_or_else(|| missing("Bitcoin"))?
                    .get_tip_height()
                    .await
            }
            ChainKind::Liquid(_) => {
                self.chain
                    .liquid_client()
                    .ok_or_else(|| missing("Liquid"))?
                    .get_tip_height()
                    .await
            }
        }
    }

    async fn tx_confirmed(&self, record: &SwapRecord, txid: &str) -> Result<bool, Error> {
        let missing = |chain: &str| Error::Generic(format!("no {chain} chain client configured"));
        let bad_txid = |e: &dyn fmt::Display| Error::Generic(format!("txid {txid}: {e}"));
        // The transaction's first output is in a block exactly when the
        // transaction is.
        let status = match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                let client = self
                    .chain
                    .bitcoin_client()
                    .ok_or_else(|| missing("Bitcoin"))?;
                let txid: bitcoin::Txid = txid.parse().map_err(|e| bad_txid(&e))?;
                let tx = client.get_tx(txid).await?;
                let out = tx
                    .output
                    .first()
                    .ok_or_else(|| Error::Generic(format!("{txid} has no outputs")))?;
                client
                    .get_output_status(&bitcoin::OutPoint::new(txid, 0), &out.script_pubkey)
                    .await?
            }
            ChainKind::Liquid(_) => {
                let client = self
                    .chain
                    .liquid_client()
                    .ok_or_else(|| missing("Liquid"))?;
                let txid: elements::Txid = txid.parse().map_err(|e| bad_txid(&e))?;
                let tx = client.get_tx(txid).await?;
                let out = tx
                    .output
                    .first()
                    .ok_or_else(|| Error::Generic(format!("{txid} has no outputs")))?;
                client
                    .get_output_status(&elements::OutPoint::new(txid, 0), &out.script_pubkey)
                    .await?
            }
        };
        Ok(status.is_some_and(|s| s.block_height.is_some()))
    }

    async fn lockup_unspent(&self, record: &SwapRecord) -> Result<bool, Error> {
        Ok(!self.lockup_utxos(record).await?.is_empty())
    }
}

/// Blocks a reverse swap's lockup must have left before its timeout when
/// `start` hands out the invoice: room for the lockup to confirm, and then
/// the claim path's own safety margin, which refuses a claim this close to
/// the maker's refund ([`crate::swaps::ClaimPolicy`]: 6 on Bitcoin, 60 on
/// Liquid, roughly an hour each). An invoice whose lockup could not be
/// claimed in time is never one to pay. Twice the margin unless overridden,
/// and never below one and a half times the margin.
/// The fourteen-day bound assumes ten-minute Bitcoin blocks; test networks
/// (Mutinynet's thirty-second blocks) only get the timeout checked to lie
/// ahead of the tip.
fn submarine_refund_timeout(
    network: Network,
    chain: ChainKind,
    response: &CreateSubmarineResponse,
    tip: u32,
) -> Result<(), Error> {
    if network == Network::Mainnet {
        return response.validate_timeout(chain, tip);
    }
    if response.timeout_block_height <= u64::from(tip) {
        return Err(Error::Protocol(format!(
            "Timeout already passed: {} at tip {tip}",
            response.timeout_block_height
        )));
    }
    Ok(())
}

fn reverse_timeout_headroom(chain: ChainKind, overrides: ReverseTimeoutHeadroom) -> u32 {
    use crate::swaps::ClaimPolicy;
    let (margin, given) = match chain {
        ChainKind::Bitcoin(_) => (
            ClaimPolicy::BITCOIN_SAFETY_MARGIN_BLOCKS,
            overrides.bitcoin_blocks,
        ),
        ChainKind::Liquid(_) => (
            ClaimPolicy::LIQUID_SAFETY_MARGIN_BLOCKS,
            overrides.liquid_blocks,
        ),
    };
    given.map_or(2 * margin, |blocks| blocks.max(margin + margin / 2))
}

// ---------------------------------------------------------------------------
// Pricing and validation

/// `ceil(amount * percent / 100)`, percent as the maker publishes it (e.g. 0.5).
fn percent_fee(amount: u64, percent: f64) -> u64 {
    let basis_points = (percent * 10_000.0).round() as u128;
    let scaled = amount as u128 * basis_points;
    scaled.div_ceil(1_000_000) as u64
}

/// A card's service fee on `amount`, as `(maker, partner)`.
///
/// `percent` is the card's `percentage`, which includes the partner fee, and
/// `partner_percent` its `partnerPercentage`. The maker charges the two
/// separately, `floor(P × amount) + floor(E × amount)`, so they are computed
/// separately here too: the maker's part rounded up as for an anonymous quote,
/// so a quote never understates what the swap costs, and the partner's part
/// exactly. A partner percentage the card's own percentage cannot hold is no
/// partner fee.
fn split_service_fee(amount: u64, percent: f64, partner_percent: Option<f64>) -> (u64, u64) {
    let partner_percent = partner_percent.filter(|p| p.is_finite() && *p > 0.0 && *p <= percent);
    // Capped at the amount, never at a sentinel: a partner percentage of 100
    // or more is then the whole amount, which the callers' additions can hold.
    // (They refuse a card whose percentage is 100 or more before getting here.)
    let partner = partner_fee_part(amount, amount, partner_percent);
    let own = percent_fee(amount, percent - partner_percent.unwrap_or(0.0));
    (own, partner)
}

/// The smallest deposit that pays out `target` after `miner` and a service fee
/// of `floor(percent × deposit)`. A maker that floors the partner fee apart
/// from its own may ask for one unit less, never for more.
fn deposit_covering(target: u64, miner: u64, percent: f64) -> u64 {
    let needed = target as u128 + miner as u128;
    let divisor = 1_000_000u128
        .saturating_sub((percent * 10_000.0).round() as u128)
        .max(1);
    let deposit = needed.saturating_sub(1) * 1_000_000 / divisor + 1;
    u64::try_from(deposit).unwrap_or(u64::MAX)
}

fn miner_fee_total(fees: &PairMinerFees) -> u64 {
    fees.lockup + fees.claim
}

/// Parses `value` as an address (or BOLT11 invoice) of `asset`'s layer and
/// checks it belongs to `network`, so a malformed or wrong-network value is a
/// local error before the maker is contacted.
fn check_address(
    value: &str,
    asset: &Asset,
    network: Network,
    what: &str,
) -> Result<(), SwapError> {
    let layer = asset.layer();
    let invalid = |e: &dyn fmt::Display| {
        SwapError::new(
            SwapErrorCode::InvalidDestination,
            format!("{what} {value} is not a valid {layer:?} address: {e}"),
        )
    };
    let wrong_network = || {
        SwapError::new(
            SwapErrorCode::WrongNetworkAddress,
            format!("{what} {value} is not a {network:?} {layer:?} address"),
        )
    };
    let on_network = match layer {
        Layer::Arkade | Layer::Spark => return Ok(()),
        Layer::Bitcoin => value
            .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
            .map_err(|e| invalid(&e))?
            .is_valid_for_network(network.into()),
        Layer::Liquid => {
            let address: elements::Address = value.parse().map_err(|e| invalid(&e))?;
            let expected: &'static elements::AddressParams = LiquidChain::from(network).into();
            *address.params == *expected
        }
        Layer::Lightning => {
            let invoice: lightning_invoice::Bolt11Invoice =
                value.trim().parse().map_err(|e| invalid(&e))?;
            invoice.currency() == lightning_currency(network)
        }
    };
    if on_network {
        Ok(())
    } else {
        Err(wrong_network())
    }
}

fn lightning_currency(network: Network) -> lightning_invoice::Currency {
    match network {
        Network::Mainnet => lightning_invoice::Currency::Bitcoin,
        Network::Testnet => lightning_invoice::Currency::BitcoinTestnet,
        Network::Signet => lightning_invoice::Currency::Signet,
        Network::Regtest => lightning_invoice::Currency::Regtest,
    }
}

/// What this layer reads off a BOLT11 invoice.
struct InvoiceTerms {
    /// Satoshis, when the invoice names an amount.
    amount_sat: Option<u64>,
    /// Unix seconds after which the invoice can no longer be paid.
    expires_at: u64,
}

fn decode_invoice(invoice: &str) -> Result<InvoiceTerms, SwapError> {
    let parsed: lightning_invoice::Bolt11Invoice = invoice.trim().parse().map_err(|e| {
        SwapError::new(
            SwapErrorCode::InvalidDestination,
            format!("invalid BOLT11: {e}"),
        )
    })?;
    Ok(InvoiceTerms {
        amount_sat: parsed.amount_milli_satoshis().map(|msat| msat / 1000),
        // `None` only when timestamp plus expiry overflows: never, in practice.
        expires_at: parsed.expires_at().map_or(u64::MAX, |at| at.as_secs()),
    })
}

/// Refuses an invoice with less than [`MIN_INVOICE_VALIDITY`] left, by the
/// local clock: the maker could not pay it in time, so a swap funded against
/// it could only be refunded.
fn check_invoice_unexpired(terms: &InvoiceTerms) -> Result<(), SwapError> {
    let now = unix_now();
    let needed = MIN_INVOICE_VALIDITY.as_secs();
    if now.saturating_add(needed) >= terms.expires_at {
        let left = terms.expires_at.saturating_sub(now);
        return Err(SwapError::new(
            SwapErrorCode::InvoiceExpired,
            format!(
                "the invoice has {left} s of validity left and a swap needs more than {needed}; \
                 ask the payee for a new one"
            ),
        ));
    }
    Ok(())
}

/// A swap id names a store entry — a file, for a file store — so a maker
/// cannot be allowed to pick anything but a plain token.
pub fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

struct Transition {
    phase: SwapPhase,
    funded_seen: bool,
}

/// Boltz statuses onto the shared machine. A submarine that expires or whose
/// invoice fails after we funded it is refundable; before funding there is
/// nothing to refund. A reverse swap never needs a refund from us — the
/// maker's hold invoice expires on its own — so every failure there is `Failed`.
fn map_status(protocol: Protocol, status: &str, state: &SwapState) -> Transition {
    let refundable = if protocol == Protocol::BoltzSubmarine && state.funded_seen {
        SwapPhase::Refundable
    } else {
        SwapPhase::Failed
    };
    let t = |phase, funded_seen| Transition { phase, funded_seen };
    match status {
        "swap.created" | "invoice.set" | "minerfee.paid" => t(SwapPhase::AwaitingFunding, false),
        "transaction.mempool" | "transaction.zeroconf.rejected" => t(SwapPhase::Funded, true),
        "transaction.confirmed" | "invoice.pending" => t(SwapPhase::Locked, true),
        "transaction.claim.pending" => t(SwapPhase::Claiming, true),
        "invoice.paid" | "invoice.settled" | "transaction.claimed" => t(SwapPhase::Settled, false),
        "transaction.refunded" => t(SwapPhase::Refunded, false),
        // The maker reclaimed its own lockup. A reverse swap has nothing left
        // to claim. `.mempool` is not emitted and is accepted the same way.
        // A submarine refund of the taker's lockup is `transaction.refunded`.
        "transaction.refunded.confirmed" | "transaction.refunded.mempool" => {
            if protocol == Protocol::BoltzReverse {
                t(SwapPhase::Failed, false)
            } else {
                t(
                    if state.funded_seen {
                        SwapPhase::Funded
                    } else {
                        SwapPhase::AwaitingFunding
                    },
                    false,
                )
            }
        }
        // Only a submarine swap has a lockup of ours to take back; a reverse
        // swap that fails is over, whatever the maker calls it.
        "transaction.lockupFailed" | "invoice.failedToPay" => {
            if protocol == Protocol::BoltzSubmarine {
                t(SwapPhase::Refundable, true)
            } else {
                t(SwapPhase::Failed, false)
            }
        }
        "swap.expired" | "invoice.expired" | "transaction.failed" | "invoice.error" => {
            t(refundable, false)
        }
        _ => t(
            if state.funded_seen {
                SwapPhase::Funded
            } else {
                SwapPhase::AwaitingFunding
            },
            false,
        ),
    }
}

/// Whether every output but a Liquid fee, whose script is empty, pays
/// `script`, as in the claims and refunds this layer builds.
fn pays_only(output_scripts: &[String], script: &str) -> bool {
    let mut paid = output_scripts.iter().filter(|out| !out.is_empty());
    paid.clone().next().is_some() && paid.all(|out| out.eq_ignore_ascii_case(script))
}

/// Whether a reverse swap's claim has been started, saved or broadcast.
fn claim_under_way(state: &SwapState) -> bool {
    state.claim_started || state.pending_claim.is_some() || state.claim_txid.is_some()
}

/// Whether a failed refund attempt is one that waiting can fix: the timelock
/// has not matured yet, or the chain or the maker could not be reached. A
/// malformed address, a signing error or a spend the chain refused will fail
/// the same way every time, so retrying it only hides it. A 4xx answer to a
/// broadcast is a refusal, except one that names a timelock not yet final.
fn spend_error_is_transient(error: &Error) -> bool {
    match error {
        // A locked device or a signer that timed out may answer next time.
        Error::Locktime(_) | Error::IO(_) | Error::HTTP(_) | Error::Signer(_) => true,
        Error::HTTPStatusNotSuccess(status, _) => !status.is_client_error(),
        #[cfg(feature = "esplora")]
        Error::Esplora(message) => {
            !message.starts_with("Broadcast rejected (4") || message.contains("non-final")
        }
        _ => false,
    }
}

/// Whether a refund spending a lockup that times out at `timeout` can enter
/// the block after `tip`: its locktime must be below that block's height.
fn refund_timelock_matured(tip: u64, timeout: u64) -> bool {
    tip >= timeout
}

/// Whether a broadcast was refused because an input is missing or already
/// spent: the one answer that says the saved transaction can never confirm
/// as it stands.
fn inputs_missing_or_spent(error: &Error) -> bool {
    let message = error.message().to_lowercase();
    [
        "missingorspent",
        "missing-inputs",
        "missing inputs",
        "txn-mempool-conflict",
    ]
    .iter()
    .any(|answer| message.contains(answer))
}

/// The least validity an invoice must have left for a swap to be started
/// against it: room for the lockup to be funded and the maker to pay.
pub const MIN_INVOICE_VALIDITY: Duration = Duration::from_secs(600);

// ---------------------------------------------------------------------------
// A swap in flight

/// The two spends this layer signs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spend {
    Claim,
    Refund,
}

impl Spend {
    fn name(self) -> &'static str {
        match self {
            Spend::Claim => "claim",
            Spend::Refund => "refund",
        }
    }

    fn pending(self, record: &mut SwapRecord) -> &mut Option<SignedTx> {
        match self {
            Spend::Claim => &mut record.state.pending_claim,
            Spend::Refund => &mut record.state.pending_refund,
        }
    }
}

/// A handle over one record. Drive it with [`Swap::tick`] for one observation,
/// [`Swap::watch`] to follow it to the end, or [`Swap::settled`] to wait.
///
/// Every handle one [`KaleidoSwap`] gives out on the same id — from `start`,
/// `swap` or `resume` — shares one lock: a tick or refund waits for any other
/// in flight on that swap, then reloads the record from the store before it
/// acts, so it sees a claim or refund another handle already recorded.
/// Separate instances over one store do not share it.
pub struct Swap {
    env: Arc<Env>,
    lock: Arc<AsyncMutex<()>>,
    current: std::sync::Mutex<SwapRecord>,
    /// Phase changes since the last drain, so a watcher sees every step a
    /// single `tick` took, not only where it ended.
    transitions: std::sync::Mutex<Vec<SwapPhase>>,
    /// Whether the last tick or refund failed in a way another attempt can
    /// get past (an immature timelock, a chain or maker outage, a claim
    /// broadcast with time left before the timeout), as opposed to one that
    /// will fail the same way again. Cleared as each attempt starts.
    retryable: std::sync::atomic::AtomicBool,
}

impl fmt::Debug for Swap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = self.current.lock().unwrap();
        f.debug_struct("Swap")
            .field("id", &r.id)
            .field("protocol", &r.protocol)
            .field("phase", &r.phase)
            .finish_non_exhaustive()
    }
}

impl Swap {
    fn new(env: Arc<Env>, record: SwapRecord) -> Self {
        Self {
            lock: env.swap_lock(&record.id),
            env,
            current: std::sync::Mutex::new(record),
            transitions: std::sync::Mutex::new(vec![]),
            retryable: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The phase changes recorded since the previous call.
    pub fn drain_transitions(&self) -> Vec<SwapPhase> {
        std::mem::take(&mut *self.transitions.lock().unwrap())
    }

    pub fn id(&self) -> String {
        self.current.lock().unwrap().id.clone()
    }

    pub fn protocol(&self) -> Protocol {
        self.current.lock().unwrap().protocol
    }

    pub fn phase(&self) -> SwapPhase {
        self.current.lock().unwrap().phase
    }

    pub fn action(&self) -> SwapAction {
        self.current.lock().unwrap().action()
    }

    /// The record as this handle last saw it.
    pub fn record(&self) -> SwapRecord {
        self.current.lock().unwrap().clone()
    }

    async fn persist(&self, update: impl FnOnce(&mut SwapRecord)) -> Result<SwapRecord, SwapError> {
        let mut next = self.record();
        update(&mut next);
        // A swap that has ended leaves nothing saved to broadcast.
        if matches!(next.phase, SwapPhase::Settled | SwapPhase::Refunded) {
            next.state.pending_claim = None;
            next.state.pending_refund = None;
        }
        next.updated_at = unix_now();
        self.env.store.put(&next).await.map_err(|e| SwapError {
            code: SwapErrorCode::StoreFailed,
            message: format!("could not persist swap {}: {}", next.id, e.message),
            swap_id: Some(next.id.clone()),
        })?;
        let mut current = self.current.lock().unwrap();
        if next.phase != current.phase {
            self.transitions.lock().unwrap().push(next.phase);
        }
        *current = next.clone();
        Ok(next)
    }

    /// Takes up what another handle on this swap persisted since this one
    /// last looked. Called with the swap's lock held; the store is the
    /// record of truth, since every change lands there first.
    async fn reload(&self) -> Result<(), SwapError> {
        let id = self.id();
        let Some(stored) = self.env.store.get(&id).await? else {
            return Ok(());
        };
        self.env.validate_record(&stored, Some(&id))?;
        let mut current = self.current.lock().unwrap();
        if stored.phase != current.phase {
            self.transitions.lock().unwrap().push(stored.phase);
        }
        *current = stored;
        Ok(())
    }

    async fn signer(&self) -> Result<IndexedSigner<'_>, SwapError> {
        IndexedSigner::new(self.env.signer.as_ref(), self.record().state.swap_index).await
    }

    /// One observation of the maker plus whatever action it calls for.
    /// Returns once that action's broadcast is recorded; the maker's own
    /// progress past it shows up on the next tick.
    pub async fn tick(&self) -> Result<SwapRecord, SwapError> {
        let _held = self.lock.lock().await;
        self.set_retryable(false);
        self.reload().await?;
        self.tick_locked().await
    }

    fn set_retryable(&self, retryable: bool) {
        self.retryable
            .store(retryable, std::sync::atomic::Ordering::Relaxed);
    }

    async fn tick_locked(&self) -> Result<SwapRecord, SwapError> {
        let before = self.record().phase;
        let result = self.tick_on_status().await;
        // Past its timeout a reverse swap whose preimage never left is over,
        // whatever the maker says: the Lightning payment goes back. Asked
        // last, and only when nothing moved, so that a slow chain server does
        // not hold back what the maker reports.
        let after = self.record();
        if after.phase == before
            && !before.is_terminal()
            && self.unclaimed_past_timeout(&after).await.unwrap_or(false)
        {
            return self.persist(|r| r.phase = SwapPhase::Failed).await;
        }
        result
    }

    async fn tick_on_status(&self) -> Result<SwapRecord, SwapError> {
        let mut before = self.record();
        if before.phase.is_terminal() {
            return Ok(before);
        }
        let reverse = before.protocol == Protocol::BoltzReverse;
        let status = match self.env.maker.swap_status(&before.id).await {
            Ok(status) => status,
            // A claim under way does not wait on the maker.
            Err(_) if reverse && claim_under_way(&before.state) => {
                return self.follow_claim(None).await
            }
            Err(e) if !reverse => {
                return self
                    .follow_without_maker(SwapError::from_core(e, Some(&before.id)))
                    .await
            }
            Err(e) => return Err(SwapError::from_core(e, Some(&before.id))),
        };
        let Transition {
            mut phase,
            mut funded_seen,
        } = map_status(before.protocol, &status, &before.state);

        // Once a claim is under way, or the maker reports the payment taken,
        // the chain decides how a reverse swap ends: it is settled when our
        // claim confirms, failed when something else spends the lockup.
        if reverse
            && (claim_under_way(&before.state)
                || matches!(phase, SwapPhase::Claiming | SwapPhase::Settled))
        {
            return self.follow_claim(Some(&status)).await;
        }
        let chain_err = |e: Error| self.chain_error(e);

        // A refund we broadcast ends the swap once it confirms, whatever the
        // maker reports: its status never says so for a submarine swap.
        if let Some(txid) = before.state.refund_txid.clone() {
            match self.recorded_refund_confirmed(&txid).await? {
                Some(true) => return self.refund_confirmed(&txid, Some(&status)).await,
                Some(false) => {}
                None => {
                    before = self.record();
                    Transition { phase, funded_seen } =
                        map_status(before.protocol, &status, &before.state);
                }
            }
        }

        // The maker's word does not end a submarine swap whose lockup nothing
        // has spent: the funds are still ours to take back. It waits as
        // `Claiming` for the maker's claim, and is refunded once the timelock
        // matures without one.
        if before.protocol == Protocol::BoltzSubmarine && phase == SwapPhase::Settled {
            let spender = self
                .env
                .flows
                .lockup_spender(&before)
                .await
                .map_err(chain_err)?;
            match spender {
                // The maker claimed.
                Some(spender) if !spender.pays_swap => {}
                // Our refund is out, though its broadcast was never recorded.
                Some(spender) if before.state.refund_txid.is_none() => {
                    return self.follow_own_refund(&spender.txid, Some(&status)).await;
                }
                _ if before.state.refund_txid.is_some() => phase = SwapPhase::Refundable,
                _ => {
                    if self
                        .env
                        .flows
                        .lockup_unspent(&before)
                        .await
                        .map_err(chain_err)?
                    {
                        funded_seen = true;
                        phase = if self
                            .refund_timelock_open(&before)
                            .await
                            .map_err(chain_err)?
                        {
                            SwapPhase::Refundable
                        } else {
                            SwapPhase::Claiming
                        };
                    }
                }
            }
        }

        // Nor does a refund the maker reports: funds still at the lockup are
        // refunded, and a refund of ours is followed until it confirms.
        if before.protocol == Protocol::BoltzSubmarine && phase == SwapPhase::Refunded {
            match self
                .env
                .flows
                .lockup_spender(&before)
                .await
                .map_err(chain_err)?
            {
                Some(spender) if spender.pays_swap => {
                    return self.follow_own_refund(&spender.txid, Some(&status)).await;
                }
                Some(_) => phase = SwapPhase::Settled,
                None if before.state.refund_txid.is_some() => phase = SwapPhase::Refundable,
                None if self
                    .env
                    .flows
                    .lockup_unspent(&before)
                    .await
                    .map_err(chain_err)? =>
                {
                    phase = SwapPhase::Refundable;
                    funded_seen = true;
                }
                // Funded, by what an earlier poll saw: the chain client has
                // not caught up.
                None if before.state.funded_seen => phase = before.phase,
                None => phase = SwapPhase::Failed,
            }
        }

        // An expired or failed submarine swap has something to refund when
        // its lockup holds funds, whether or not a poll saw them arrive. The
        // chain decides; an unreadable chain decides nothing yet.
        if before.protocol == Protocol::BoltzSubmarine
            && phase == SwapPhase::Failed
            && before.state.refund_txid.is_none()
            && self
                .env
                .flows
                .lockup_unspent(&before)
                .await
                .map_err(chain_err)?
        {
            phase = SwapPhase::Refundable;
            funded_seen = true;
        }

        // Past its timelock an untouched lockup is taken back whatever the
        // maker still reports. A chain that cannot be read is asked again on
        // the next tick.
        if !phase.is_terminal() && self.refund_due(&before).await.unwrap_or(false) {
            phase = SwapPhase::Refundable;
            funded_seen = true;
        }

        // A claim or refund saved before a broadcast whose outcome was never
        // recorded — the process stopped in between — is finished before
        // anything else is decided: the chain may already have it, and a
        // second one signed now would spend the same lockup.
        if !matches!(phase, SwapPhase::Settled | SwapPhase::Refunded) {
            if let Some(tx) = before.state.pending_refund.clone() {
                return self.broadcast_saved(Spend::Refund, tx, Some(&status)).await;
            }
            if let Some(tx) = before.state.pending_claim.clone() {
                return self.broadcast_saved_claim(tx, Some(&status)).await;
            }
        }

        // A refund we already broadcast is not undone by the maker still
        // reporting the phase that triggered it.
        if before.state.refund_txid.is_some() && !phase.is_terminal() {
            return self
                .persist(|r| {
                    r.raw_status = status.clone();
                    r.phase = SwapPhase::Refunding;
                })
                .await;
        }

        self.persist(|r| {
            r.raw_status = status.clone();
            r.phase = phase;
            if funded_seen {
                r.state.funded_seen = true;
            }
        })
        .await?;

        match (phase, before.protocol) {
            (SwapPhase::Locked, Protocol::BoltzReverse) => self.claim_now().await,
            (SwapPhase::Refundable, _) => self.refund_now().await,
            _ => Ok(self.record()),
        }
    }

    /// Whether the lockup holds funds that no transaction spends, in a block
    /// or in the mempool.
    async fn lockup_left(&self, record: &SwapRecord) -> Result<bool, Error> {
        Ok(self.env.flows.lockup_outputs(record).await?.left)
    }

    /// Takes a refund of ours that is on the chain, recorded or not, one step.
    async fn follow_own_refund(
        &self,
        txid: &str,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        let confirmed = self.env.flows.tx_confirmed(&record, txid).await;
        if confirmed.map_err(|e| self.chain_error(e))? {
            return self.refund_confirmed(txid, status).await;
        }
        self.record_sent(Spend::Refund, txid, status).await
    }

    /// A refund confirmed. What it left at the lockup address, another
    /// deposit, is refunded next; with nothing left the swap ends: `Settled`
    /// if the maker took a deposit too, `Refunded` otherwise. A remainder
    /// that cannot be refunded, as one below its own fee, does not keep the
    /// swap open.
    async fn refund_confirmed(
        &self,
        txid: &str,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        if let Some(tx) = record.state.pending_refund.clone() {
            if tx.txid != txid {
                return self.broadcast_saved(Spend::Refund, tx, status).await;
            }
        }
        let outputs = self.env.flows.lockup_outputs(&record).await;
        let outputs = outputs.map_err(|e| self.chain_error(e))?;
        if outputs.left {
            self.persist(|r| {
                if let Some(status) = status {
                    r.raw_status = status.to_string();
                }
            })
            .await?;
            match self.start_refund().await {
                Err(e) if self.refund_impossible(&e) => {
                    log::warn!("Swap {}: remainder not refunded: {}", record.id, e.message);
                }
                result => return result,
            }
        }
        self.persist(|r| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
            r.state.refund_txid = Some(txid.to_string());
            r.phase = if outputs.taken {
                SwapPhase::Settled
            } else {
                SwapPhase::Refunded
            };
        })
        .await
    }

    /// Whether a refund failed for good before anything was signed.
    fn refund_impossible(&self, error: &SwapError) -> bool {
        !self.keeps_watching(error) && self.record().state.pending_refund.is_none()
    }

    fn chain_error(&self, e: Error) -> SwapError {
        SwapError::for_swap(
            SwapErrorCode::ChainUnreachable,
            format!("could not read the chain: {e:?}"),
            &self.id(),
        )
    }

    /// Whether a submarine swap's lockup holds something to be taken back
    /// without the maker: its timelock has matured and nothing spends it.
    async fn refund_due(&self, record: &SwapRecord) -> Result<bool, Error> {
        Ok(record.protocol == Protocol::BoltzSubmarine
            && record.state.refund_txid.is_none()
            && self.refund_timelock_open(record).await?
            && self.lockup_left(record).await?)
    }

    /// Takes a submarine swap one step on what the chain shows while the
    /// maker does not answer: a confirmed spend of the lockup ends the swap,
    /// a saved refund is broadcast, and a lockup past its timelock is
    /// refunded. Anything else waits for the maker, whose `error` is
    /// returned.
    async fn follow_without_maker(&self, error: SwapError) -> Result<SwapRecord, SwapError> {
        let mut record = self.record();
        let chain_err = |e: Error| self.chain_error(e);
        let flows = &self.env.flows;
        if let Some(txid) = record.state.refund_txid.clone() {
            if self.recorded_refund_confirmed(&txid).await?.is_none() {
                record = self.record();
            }
        }
        // A refund of ours comes first; the maker's claim ends the swap even
        // with another deposit left, which `refund` takes back.
        let spender = flows.lockup_spender(&record).await.map_err(chain_err)?;
        if let Some(spender) = &spender {
            let confirmed = flows
                .tx_confirmed(&record, &spender.txid)
                .await
                .map_err(chain_err)?;
            if confirmed && !spender.pays_swap {
                return self.persist(|r| r.phase = SwapPhase::Settled).await;
            }
            if confirmed {
                return self.refund_confirmed(&spender.txid, None).await;
            }
            if spender.pays_swap && record.state.refund_txid.is_none() {
                return self.record_sent(Spend::Refund, &spender.txid, None).await;
            }
            return Err(error);
        }
        if let Some(tx) = record.state.pending_refund.clone() {
            return self.broadcast_saved(Spend::Refund, tx, None).await;
        }
        if !self.refund_due(&record).await.map_err(chain_err)? {
            return Err(error);
        }
        self.start_refund().await
    }

    async fn start_refund(&self) -> Result<SwapRecord, SwapError> {
        self.persist(|r| {
            r.phase = SwapPhase::Refundable;
            r.state.funded_seen = true;
        })
        .await?;
        self.refund_now().await
    }

    /// Whether a submarine swap's script-path refund can confirm.
    async fn refund_timelock_open(&self, record: &SwapRecord) -> Result<bool, Error> {
        let CreateResponse::BoltzSubmarine(r) = &record.state.response else {
            return Ok(false);
        };
        let tip = u64::from(self.env.flows.lockup_tip_height(record).await?);
        Ok(refund_timelock_matured(tip, r.timeout_block_height))
    }

    async fn unclaimed_past_timeout(&self, record: &SwapRecord) -> Result<bool, Error> {
        let CreateResponse::BoltzReverse(r) = &record.state.response else {
            return Ok(false);
        };
        if claim_under_way(&record.state)
            || self.env.flows.lockup_tip_height(record).await? < r.timeout_block_height
        {
            return Ok(false);
        }
        // An older copy of the record may not know of a claim that went out.
        let spender = self.env.flows.lockup_spender(record).await?;
        Ok(!spender.is_some_and(|s| s.pays_swap))
    }

    async fn claim_now(&self) -> Result<SwapRecord, SwapError> {
        // A first claim past the timeout would only reveal the preimage.
        let past = self.unclaimed_past_timeout(&self.record()).await;
        if past.unwrap_or(false) {
            return self.persist(|r| r.phase = SwapPhase::Failed).await;
        }
        let rate = self.spend_fee_rate(Spend::Claim, &self.record()).await?;
        self.claim_at(rate).await
    }

    /// Signs, saves and broadcasts a claim at `rate`.
    async fn claim_at(&self, rate: f64) -> Result<SwapRecord, SwapError> {
        let signer = self.signer().await?;
        let record = self.record();
        let preimage = swap_preimage(
            self.env.signer.as_ref(),
            signer.index,
            record.state.preimage_salt.as_deref(),
        )
        .await?;
        let attempt = ClaimAttempt {
            fee_sat_per_vb: rate,
            preimage_out: record.state.claim_started.into(),
            swap: Some(self),
        };
        let tx = match self
            .env
            .flows
            .sign_claim(&record, &signer, &preimage, &attempt)
            .await
        {
            Ok(tx) => tx,
            Err(e) => {
                let retryable = attempt.preimage_out()
                    || spend_error_is_transient(&e)
                    || self.claim_has_time(&record).await.unwrap_or(true);
                self.set_retryable(retryable);
                return Err(SwapError::from_core(e, Some(&record.id)));
            }
        };
        let saved = self
            .persist(|r| {
                r.state.pending_claim = Some(tx.clone());
                r.state.claim_fee_rate = Some(rate);
            })
            .await;
        // With the preimage out, a store that fails does not hold the claim
        // back: the chain shows it to the next tick.
        if !attempt.preimage_out() {
            saved?;
        }
        self.broadcast_saved(Spend::Claim, tx, None).await
    }

    /// The rate to replace an unconfirmed claim at, when the current one has
    /// risen clear of the rate it was signed at and the fee cap leaves room.
    /// Bitcoin only: a cooperative Liquid claim does not signal
    /// replaceability.
    async fn claim_bump_rate(&self) -> Option<f64> {
        let record = self.record();
        let signed = record.state.claim_fee_rate?;
        if matches!(DefaultFlows::chain_kind(&record), ChainKind::Liquid(_)) {
            return None;
        }
        let rate = self.spend_fee_rate(Spend::Claim, &record).await.ok()?;
        let bumped = rate.max(replacement_rate(signed));
        (rate > signed * CLAIM_BUMP_TRIGGER && bumped <= self.under_way_rate_cap(&record))
            .then_some(bumped)
    }

    /// The highest rate a claim already under way is signed at.
    fn under_way_rate_cap(&self, record: &SwapRecord) -> f64 {
        let rules = &self.env.fee_rules;
        let liquid = matches!(DefaultFlows::chain_kind(record), ChainKind::Liquid(_));
        let percent = rules.max_fee_percent.max(UNDER_WAY_CLAIM_MAX_FEE_PERCENT);
        lockup_amount(record) as f64 * percent / 100.0 / spend_vsize(liquid) as f64
    }

    /// Broadcasts a saved claim, or, when the chain does not take it and the
    /// current rate is well above its own, one signed anew.
    async fn broadcast_saved_claim(
        &self,
        tx: SignedTx,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let result = self.broadcast_saved(Spend::Claim, tx, status).await;
        let refused = result
            .as_ref()
            .is_err_and(|e| e.code != SwapErrorCode::StoreFailed);
        let state = self.record().state;
        if refused && state.claim_started && state.pending_claim.is_some() {
            if let Some(rate) = self.claim_bump_rate().await {
                return self.claim_at(rate).await;
            }
        }
        result
    }

    /// Whether a recorded claim or refund is in a block, or `None` when the
    /// chain no longer has it: replaced or dropped from the mempool.
    async fn spend_confirmed(
        &self,
        record: &SwapRecord,
        txid: &str,
    ) -> Result<Option<bool>, Error> {
        let error = match self.env.flows.tx_confirmed(record, txid).await {
            Ok(confirmed) => return Ok(Some(confirmed)),
            Err(error) => error,
        };
        let tx = SignedTx {
            txid: txid.to_string(),
            hex: String::new(),
        };
        if self.env.flows.tx_seen(record, &tx).await? {
            return Err(error);
        }
        Ok(None)
    }

    /// [`Self::spend_confirmed`] for the recorded refund, which is forgotten
    /// when the chain no longer has it: the lockup is refunded again.
    async fn recorded_refund_confirmed(&self, txid: &str) -> Result<Option<bool>, SwapError> {
        let confirmed = self.spend_confirmed(&self.record(), txid).await;
        let confirmed = confirmed.map_err(|e| self.chain_error(e))?;
        if confirmed.is_none() {
            self.persist(|r| {
                r.state.refund_txid = None;
                if r.phase == SwapPhase::Refunding {
                    r.phase = SwapPhase::Refundable;
                }
            })
            .await?;
        }
        Ok(confirmed)
    }

    /// Takes a reverse swap's claim one step on what the chain shows: a
    /// saved claim is broadcast, a recorded one settles the swap once it
    /// confirms, and a lockup still unspent is claimed. A lockup spent by
    /// anything that does not pay this swap fails it.
    async fn follow_claim(&self, status: Option<&str>) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        let chain_err = |e: Error| {
            SwapError::for_swap(
                SwapErrorCode::ChainUnreachable,
                format!("could not read the chain: {e:?}"),
                &record.id,
            )
        };
        let with_status = |r: &mut SwapRecord| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
        };
        if let Some(tx) = record.state.pending_claim.clone() {
            return self.broadcast_saved_claim(tx, status).await;
        }
        if let Some(txid) = record.state.claim_txid.clone() {
            if self
                .spend_confirmed(&record, &txid)
                .await
                .map_err(chain_err)?
                == Some(true)
            {
                return self
                    .persist(|r| {
                        with_status(r);
                        r.phase = SwapPhase::Settled;
                    })
                    .await;
            }
        }
        let flows = &self.env.flows;
        match flows.lockup_spender(&record).await.map_err(chain_err)? {
            Some(spender) if spender.pays_swap => {
                if record.state.claim_txid.as_deref() == Some(spender.txid.as_str()) {
                    let followed = self
                        .persist(|r| {
                            with_status(r);
                            r.phase = SwapPhase::Claiming;
                        })
                        .await?;
                    let Some(rate) = self.claim_bump_rate().await else {
                        return Ok(followed);
                    };
                    // The claim it would replace still stands.
                    self.claim_at(rate).await.or_else(|e| {
                        log::warn!("Swap {}: claim not replaced: {}", record.id, e.message);
                        Ok(self.record())
                    })
                } else {
                    self.record_sent(Spend::Claim, &spender.txid, status).await
                }
            }
            Some(spender) => {
                self.persist(|r| {
                    with_status(r);
                    r.phase = SwapPhase::Failed;
                })
                .await?;
                Err(SwapError::for_swap(
                    SwapErrorCode::SwapFailed,
                    format!(
                        "the lockup is spent by {}, which does not pay this swap",
                        spender.txid
                    ),
                    &record.id,
                ))
            }
            None => {
                // A claim the chain still has is waited on, even before
                // the lockup's history lists it.
                if let Some(txid) = &record.state.claim_txid {
                    let seen = SignedTx {
                        txid: txid.clone(),
                        hex: String::new(),
                    };
                    if flows.tx_seen(&record, &seen).await.map_err(chain_err)? {
                        return self
                            .persist(|r| {
                                with_status(r);
                                r.phase = SwapPhase::Claiming;
                            })
                            .await;
                    }
                }
                if flows.lockup_unspent(&record).await.map_err(chain_err)? {
                    let saved = self
                        .persist(|r| {
                            with_status(r);
                            r.state.claim_txid = None;
                        })
                        .await;
                    if !record.state.claim_started {
                        saved?;
                    }
                    return self.claim_now().await;
                }
                if claim_under_way(&record.state) {
                    // The lockup was there to claim; the chain client has
                    // not caught up with it, or with what spent it.
                    return self
                        .persist(|r| {
                            with_status(r);
                            r.phase = SwapPhase::Claiming;
                        })
                        .await;
                }
                // Nothing of ours was ever locked or claimed: the maker's
                // report stands until the timeout.
                let phase = if self.unclaimed_past_timeout(&record).await.unwrap_or(false) {
                    SwapPhase::Failed
                } else {
                    status
                        .map(|s| map_status(record.protocol, s, &record.state).phase)
                        .unwrap_or(record.phase)
                };
                self.persist(|r| {
                    with_status(r);
                    r.phase = phase;
                })
                .await
            }
        }
    }

    async fn refund_now(&self) -> Result<SwapRecord, SwapError> {
        let signer = self.signer().await?;
        let record = self.record();
        if record.state.refund_address.is_none() {
            return Err(SwapError::for_swap(
                SwapErrorCode::RefundAddressRequired,
                "no refund address was recorded for this swap",
                &record.id,
            ));
        }
        let rate = self.spend_fee_rate(Spend::Refund, &record).await?;
        let tx = match self.env.flows.sign_refund(&record, &signer, rate).await {
            Ok(tx) => tx,
            Err(e) => {
                self.set_retryable(spend_error_is_transient(&e));
                return Err(SwapError::from_core(e, Some(&record.id)));
            }
        };
        self.save_and_broadcast(Spend::Refund, tx).await
    }

    /// The rate a claim or refund of `record` is signed at: the fixed rate,
    /// raised to the chain's floor, or the chain's estimate under
    /// [`FeePolicy`]. Read before anything is built, so a claim refused here
    /// has handed the maker nothing.
    ///
    /// A claim already under way may have handed out the preimage, so it is
    /// never refused here. It is signed at the higher of the recorded rate
    /// (see [`SwapState::claim_fee_rate`]) and the current one (the recorded rate,
    /// or the ceiling when there is none, if no estimate can be read), held
    /// under [`UNDER_WAY_CLAIM_MAX_FEE_PERCENT`] of the lockup and never below
    /// the floor.
    async fn spend_fee_rate(&self, kind: Spend, record: &SwapRecord) -> Result<f64, SwapError> {
        let rules = &self.env.fee_rules;
        let liquid = matches!(DefaultFlows::chain_kind(record), ChainKind::Liquid(_));
        let (floor, ceiling) = rules.bounds(liquid);
        let current = match rules.fixed {
            Some(rate) => Ok(rate.max(floor)),
            None => self
                .env
                .flows
                .fee_estimates(record)
                .await
                .map(|estimates| rules.rate_from(&estimates, liquid)),
        };
        let vsize = spend_vsize(liquid) as f64;
        let amount = lockup_amount(record) as f64;
        let sent = record.state.claim_started || record.state.claim_txid.is_some();
        if kind == Spend::Claim && sent {
            let recorded = record.state.claim_fee_rate;
            let rate = match (current, recorded) {
                (Ok(current), Some(recorded)) => current.max(recorded),
                (Ok(current), None) => current,
                (Err(_), Some(recorded)) => recorded,
                (Err(_), None) => ceiling,
            };
            return Ok(rate.min(self.under_way_rate_cap(record)).max(floor));
        }
        let rate = current.map_err(|e| {
            SwapError::for_swap(
                SwapErrorCode::ChainUnreachable,
                format!("could not read fee estimates: {e:?}"),
                &record.id,
            )
        })?;
        let fee = (vsize * rate).ceil();
        if fee > amount * rules.max_fee_percent / 100.0 {
            return Err(SwapError::for_swap(
                SwapErrorCode::FeeTooHigh,
                format!(
                    "a {} at {rate} sat/vB would pay about {fee} sat of the {amount} sat lockup, \
                     over the {}% the fee policy allows",
                    kind.name(),
                    rules.max_fee_percent
                ),
                &record.id,
            ));
        }
        Ok(rate)
    }

    /// Saves a signed claim or refund, then broadcasts it: a broadcast that
    /// reaches the chain is never one the record has no trace of.
    async fn save_and_broadcast(&self, kind: Spend, tx: SignedTx) -> Result<SwapRecord, SwapError> {
        self.persist(|r| *kind.pending(r) = Some(tx.clone()))
            .await?;
        self.broadcast_saved(kind, tx, None).await
    }

    /// Broadcasts a saved claim or refund and records its txid once the
    /// chain has it: accepted now, or already there from a broadcast whose
    /// answer was lost.
    ///
    /// The saved transaction is dropped only on a definite answer that its
    /// inputs are missing or spent, and only after a fresh look at what spends
    /// the lockup: a spend paying this swap is recorded as its claim or
    /// refund, whatever its txid; any other spend ends the attempt; no spend
    /// leaves the next attempt to sign afresh. Every other failure keeps the
    /// saved transaction for the next attempt.
    async fn broadcast_saved(
        &self,
        kind: Spend,
        tx: SignedTx,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        let chain_err = |e: Error| {
            SwapError::for_swap(
                SwapErrorCode::ChainUnreachable,
                format!("could not read the chain: {e:?}"),
                &record.id,
            )
        };
        // Nobody has the preimage yet: too close to the timeout, it stays here.
        if kind == Spend::Claim && !record.state.claim_started {
            if !self.claim_has_time(&record).await.map_err(chain_err)? {
                self.persist(|r| {
                    if let Some(status) = status {
                        r.raw_status = status.to_string();
                    }
                    r.state.pending_claim = None;
                    r.state.claim_fee_rate = None;
                })
                .await?;
                return Err(SwapError::for_swap(
                    SwapErrorCode::SwapFailed,
                    "too close to the lockup's timeout to send its claim",
                    &record.id,
                ));
            }
            self.persist(|r| r.state.claim_started = true).await?;
        }
        let error = match self.env.flows.broadcast(&record, &tx).await {
            Ok(()) => return self.record_sent(kind, &tx.txid, status).await,
            Err(error) => error,
        };
        if self
            .env
            .flows
            .tx_seen(&record, &tx)
            .await
            .map_err(chain_err)?
        {
            return self.record_sent(kind, &tx.txid, status).await;
        }
        let with_status = |r: &mut SwapRecord| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
        };
        if inputs_missing_or_spent(&error) {
            let spender = self
                .env
                .flows
                .lockup_spender(&record)
                .await
                .map_err(chain_err)?;
            match spender {
                Some(spender) if spender.pays_swap => {
                    return self.record_sent(kind, &spender.txid, status).await;
                }
                Some(spender) => {
                    self.persist(|r| {
                        with_status(r);
                        *kind.pending(r) = None;
                    })
                    .await?;
                    // Another deposit may still be there to refund.
                    self.set_retryable(
                        kind == Spend::Refund && self.lockup_left(&record).await.unwrap_or(true),
                    );
                    return Err(SwapError::for_swap(
                        SwapErrorCode::SwapFailed,
                        format!(
                            "the lockup is spent by {}, which does not pay this swap",
                            spender.txid
                        ),
                        &record.id,
                    ));
                }
                None => {
                    self.persist(|r| {
                        with_status(r);
                        *kind.pending(r) = None;
                    })
                    .await?;
                    self.set_retryable(true);
                    return Err(SwapError::from_core(error, Some(&record.id)));
                }
            }
        }
        // A replacement the chain refused leaves the claim it was to replace.
        if kind == Spend::Claim
            && record.state.claim_txid.is_some()
            && !spend_error_is_transient(&error)
        {
            return self
                .persist(|r| {
                    with_status(r);
                    r.state.pending_claim = None;
                })
                .await;
        }
        // A claim that went out may have shown the preimage: it is tried
        // until something spends the lockup.
        let retryable = kind == Spend::Claim || spend_error_is_transient(&error);
        self.set_retryable(retryable);
        if status.is_some() {
            self.persist(with_status).await?;
        }
        Err(SwapError::from_core(error, Some(&record.id)))
    }

    /// Whether a reverse swap's lockup is still further from its timeout
    /// than the claim path's safety margin, by our own chain client.
    async fn claim_has_time(&self, record: &SwapRecord) -> Result<bool, Error> {
        use crate::swaps::ClaimPolicy;
        let CreateResponse::BoltzReverse(r) = &record.state.response else {
            return Ok(false);
        };
        let margin = match DefaultFlows::chain_kind(record) {
            ChainKind::Bitcoin(_) => ClaimPolicy::BITCOIN_SAFETY_MARGIN_BLOCKS,
            ChainKind::Liquid(_) => ClaimPolicy::LIQUID_SAFETY_MARGIN_BLOCKS,
        };
        let tip = self.env.flows.lockup_tip_height(record).await?;
        Ok(tip.saturating_add(margin) < r.timeout_block_height)
    }

    /// Records a claim or refund the chain has, and clears what was saved.
    async fn record_sent(
        &self,
        kind: Spend,
        txid: &str,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        self.persist(|r| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
            *kind.pending(r) = None;
            match kind {
                Spend::Claim => {
                    r.phase = SwapPhase::Claiming;
                    r.state.claim_txid = Some(txid.to_string());
                }
                Spend::Refund => {
                    r.phase = SwapPhase::Refunding;
                    r.state.refund_txid = Some(txid.to_string());
                }
            }
        })
        .await
    }

    /// Unwinds a `Refundable` swap, or a submarine swap in any phase whose
    /// lockup is unspent past its timelock, with or without the maker. The
    /// driver does this on its own; it is here for a caller who wants to
    /// decide.
    ///
    /// The driver stops at a swap's end. On a submarine swap that ended,
    /// `Settled` too, this takes back any other deposit still at its lockup
    /// address; after a maker's claim that works once the timelock matures.
    /// Follow it with [`Swap::watch`] or [`Swap::tick`] as any refund.
    pub async fn refund(&self) -> Result<SwapRecord, SwapError> {
        let _held = self.lock.lock().await;
        self.set_retryable(false);
        self.reload().await?;
        let mut record = self.record();
        if let Some(txid) = record.state.refund_txid.clone() {
            if !record.phase.is_terminal() && record.phase != SwapPhase::Refundable {
                if self.recorded_refund_confirmed(&txid).await?.is_some() {
                    return Ok(record);
                }
                record = self.record();
            }
        }
        if record.phase.is_terminal() {
            // A swap that ended can still have funds at its lockup: another
            // deposit, one that arrived late, or a claim the maker reported
            // and never made.
            let outputs = if record.protocol == Protocol::BoltzSubmarine {
                let outputs = self.env.flows.lockup_outputs(&record).await;
                outputs.map_err(|e| self.chain_error(e))?
            } else {
                LockupOutputs {
                    left: false,
                    taken: false,
                }
            };
            if !outputs.left
                && (record.phase == SwapPhase::Refunded || record.state.refund_txid.is_some())
            {
                return Ok(record);
            }
            // Once it paid, the maker co-signs no refund.
            if outputs.left && outputs.taken {
                let open = self.refund_timelock_open(&record).await;
                if !open.map_err(|e| self.chain_error(e))? {
                    self.set_retryable(true);
                    return Err(SwapError::for_swap(
                        SwapErrorCode::SwapFailed,
                        "another deposit is left at the lockup; it can be refunded once the \
                         timelock matures",
                        &record.id,
                    ));
                }
            }
            if !outputs.left {
                return Err(SwapError::for_swap(
                    SwapErrorCode::SwapFailed,
                    format!(
                        "swap {} is {}, not refundable",
                        record.id,
                        record.phase.as_str()
                    ),
                    &record.id,
                ));
            }
            return match self.start_refund().await {
                // It ends as it had.
                Err(e) if self.refund_impossible(&e) => {
                    self.persist(|r| {
                        r.phase = record.phase;
                        r.state = record.state;
                    })
                    .await?;
                    Err(e)
                }
                result => result,
            };
        }
        if let Some(tx) = record.state.pending_refund.clone() {
            return self.broadcast_saved(Spend::Refund, tx, None).await;
        }
        if record.phase != SwapPhase::Refundable {
            let due = self.refund_due(&record).await.map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::ChainUnreachable,
                    format!("could not read the chain: {e:?}"),
                    &record.id,
                )
            })?;
            if due {
                return self.start_refund().await;
            }
            return Err(SwapError::for_swap(
                SwapErrorCode::SwapFailed,
                format!(
                    "swap {} is {}, not refundable",
                    record.id,
                    record.phase.as_str()
                ),
                &record.id,
            ));
        }
        self.refund_now().await
    }

    /// Follows the swap to a terminal phase, calling `on_phase` on every
    /// transition. Resolves with the record on `Settled`; any other end is
    /// an error. A maker, chain or store it cannot reach, a refund that
    /// cannot be spent yet (its timelock has not matured and the maker will
    /// not co-sign), or a claim broadcast that failed while the lockup is
    /// still clear of its timeout, is waited out rather than ending the watch.
    pub async fn watch<F>(&self, mut on_phase: F) -> Result<SwapRecord, SwapError>
    where
        F: FnMut(SwapPhase) + Send,
    {
        self.drain_transitions();
        loop {
            let ticked = self.tick().await;
            // A tick can move the phase and then fail, as a refund that
            // cannot be spent yet does: report the move either way.
            for phase in self.drain_transitions() {
                on_phase(phase);
            }
            let record = match ticked {
                Ok(record) => record,
                Err(error) if self.keeps_watching(&error) => {
                    sleep(self.env.poll_interval).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match record.phase {
                SwapPhase::Settled => return Ok(record),
                SwapPhase::Refunded => {
                    return Err(SwapError::for_swap(
                        SwapErrorCode::SwapFailed,
                        format!("swap {} was refunded", record.id),
                        &record.id,
                    ))
                }
                SwapPhase::Failed => {
                    let code = if record.raw_status.contains("expired") {
                        SwapErrorCode::SwapExpired
                    } else {
                        SwapErrorCode::SwapFailed
                    };
                    return Err(SwapError::for_swap(
                        code,
                        format!("swap {} failed: {}", record.id, record.raw_status),
                        &record.id,
                    ));
                }
                _ => sleep(self.env.poll_interval).await,
            }
        }
    }

    /// Whether `error` is one more poll can get past: a maker, chain or
    /// store that could not be reached, or a spend that failed in a way
    /// another attempt can get past.
    fn keeps_watching(&self, error: &SwapError) -> bool {
        matches!(
            error.code,
            SwapErrorCode::MakerUnreachable
                | SwapErrorCode::ChainUnreachable
                | SwapErrorCode::StoreFailed
                | SwapErrorCode::FeeTooHigh
        ) || (error.code != SwapErrorCode::Aborted
            && self.retryable.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// [`Swap::watch`] without a listener.
    pub async fn settled(&self) -> Result<SwapRecord, SwapError> {
        self.watch(|_| {}).await
    }
}

// ---------------------------------------------------------------------------
// The instance

pub struct ResumeReport {
    /// Still in flight after one pass; follow each with `settled()` or `watch()`.
    pub resumed: Vec<Swap>,
    pub settled: Vec<SwapRecord>,
    pub refunded: Vec<SwapRecord>,
    pub failed: Vec<SwapRecord>,
    /// Swaps this pass could not move — the maker did not know them, a claim
    /// was refused — each with its error. They stay in the store, and one of
    /// them never stops the others from being resumed.
    pub errors: Vec<ResumeFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeFailure {
    pub id: String,
    pub error: SwapError,
}

pub struct KaleidoSwap {
    env: Arc<Env>,
}

impl KaleidoSwap {
    /// The constructor. `maker_url` must be given on a network KaleidoSwap
    /// runs no maker on.
    pub fn new(options: KaleidoSwapOptions) -> Result<Self, SwapError> {
        let network = options.network;
        let base_url = match &options.maker_url {
            Some(url) => url.clone(),
            None => BoltzApiClientV2::default(network)
                .map_err(|e| {
                    SwapError::new(
                        SwapErrorCode::PairUnavailable,
                        format!("KaleidoSwap runs no maker on {network:?}; pass maker_url to name one ({e:?})"),
                    )
                })?
                .base_url()
                .to_string(),
        };
        let timeout = options.maker_timeout.unwrap_or(Duration::from_secs(30));
        let api = match &options.api_key {
            Some(api_key) => KaleidoMakerClient::new(KaleidoMakerClientOptions {
                maker_url: base_url,
                api_key: api_key.clone(),
                timeout: Some(timeout),
            })
            .map_err(|e| SwapError::from_core(e, None))?
            .into_inner(),
            None => BoltzApiClientV2::new(base_url, Some(timeout))
                .map_err(|e| SwapError::from_core(e, None))?,
        };
        let maker_url = api.base_url().to_string();
        let defaults = default_chain_urls(network);
        let bitcoin_url = options
            .bitcoin_esplora_url
            .clone()
            .or_else(|| defaults.map(|d| d.0.to_string()));
        let liquid_url = options
            .liquid_esplora_url
            .clone()
            .or_else(|| defaults.map(|d| d.1.to_string()));
        let (Some(bitcoin_url), Some(liquid_url)) = (bitcoin_url, liquid_url) else {
            return Err(SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!("no default chain access on {network:?}; pass bitcoin_esplora_url and liquid_esplora_url"),
            ));
        };
        let api = Arc::new(api);
        let flows = DefaultFlows::new(
            api.clone(),
            EsploraBitcoinClient::new(network.into(), &bitcoin_url, 30),
            EsploraLiquidClient::new(network.into(), &liquid_url, 30),
        );
        Self::with_seams(options, maker_url, api, Arc::new(flows))
    }

    /// The constructor tests use: the maker and the chain steps are whatever
    /// the caller passes. Fails only on fee options it cannot use.
    pub fn with_seams(
        options: KaleidoSwapOptions,
        maker_url: String,
        maker: Arc<dyn MakerApi>,
        flows: Arc<dyn SwapFlows>,
    ) -> Result<Self, SwapError> {
        let fee_rules = FeeRules::new(options.fee_sat_per_vb, options.fee_policy)?;
        Ok(Self {
            env: Arc::new(Env {
                network: options.network,
                maker_url,
                maker,
                store: options.store,
                signer: options.signer,
                flows,
                poll_interval: options.poll_interval.unwrap_or(Duration::from_secs(2)),
                quote_ttl: options.quote_ttl.unwrap_or(Duration::from_secs(600)),
                reverse_timeout_headroom: options.reverse_timeout_headroom.unwrap_or_default(),
                fee_rules,
                swap_locks: std::sync::Mutex::new(HashMap::new()),
            }),
        })
    }

    pub fn network(&self) -> Network {
        self.env.network
    }

    /// What the maker last answered in
    /// [`ATTRIBUTION_HEADER`](crate::kaleido::ATTRIBUTION_HEADER): with
    /// [`KaleidoSwapOptions::api_key`] set, [`MakerAttribution::ApiKey`] when
    /// the maker priced or stored the request for that partner, and
    /// [`MakerAttribution::Unattributed`] when it did not recognise the key
    /// and answered with the public price. See
    /// [`BoltzApiClientV2::last_attribution`].
    pub fn last_attribution(&self) -> Option<MakerAttribution> {
        self.env.maker.last_attribution()
    }

    /// Prices `pay → receive`. The two sides decide the protocol; the
    /// amount has to be the kind that protocol is priced by.
    pub async fn quote(&self, request: QuoteRequest) -> Result<QuoteAnswer, SwapError> {
        let QuoteRequest {
            pay,
            receive,
            amount,
        } = request;
        let on_chain_btc = |a: &Asset| matches!(a, Asset::BtcOnchain | Asset::BtcLiquid);
        if pay == Asset::BtcLightning && on_chain_btc(&receive) {
            let (amount, fixes_receive) = match amount {
                Amount::Pay(amount) => (amount, false),
                Amount::Receive(amount) => (amount, true),
                Amount::Invoice(_) => {
                    return Err(SwapError::new(
                        SwapErrorCode::InvalidAmount,
                        format!("{pay} -> {receive} is priced by an amount: pass Amount::Pay or Amount::Receive, not an invoice"),
                    ))
                }
            };
            return self
                .quote_reverse(pay, receive, amount, fixes_receive)
                .await;
        }
        if on_chain_btc(&pay) && receive == Asset::BtcLightning {
            let Amount::Invoice(invoice) = amount else {
                return Err(SwapError::new(
                    SwapErrorCode::InvalidDestination,
                    format!("{pay} -> {receive} is priced against the invoice it pays: pass Amount::Invoice"),
                ));
            };
            return self.quote_submarine(pay, receive, invoice).await;
        }
        let message = unrouted(&pay, &receive);
        Ok(QuoteAnswer::Refusal(Refusal {
            from_asset: pay,
            to_asset: receive,
            reason: QuoteRefusalReason::PairUnavailable,
            limits: None,
            message,
        }))
    }

    fn expires_at(&self) -> u64 {
        unix_now() + self.env.quote_ttl.as_secs()
    }

    async fn quote_reverse(
        &self,
        from: Asset,
        to: Asset,
        amount: u64,
        fixes_receive: bool,
    ) -> Result<QuoteAnswer, SwapError> {
        let pairs = self
            .env
            .maker
            .reverse_pairs()
            .await
            .map_err(|e| SwapError::from_core(e, None))?;
        let Some(card): Option<ReversePair> =
            pairs.get(from.boltz_symbol()?, to.boltz_symbol()?).cloned()
        else {
            return Ok(QuoteAnswer::Refusal(Refusal {
                message: format!("the maker does not advertise {from} -> {to}"),
                from_asset: from,
                to_asset: to,
                reason: QuoteRefusalReason::PairUnavailable,
                limits: None,
            }));
        };
        let percent = card.fees.percentage;
        if let Some(refusal) = unusable_percentage(&from, &to, percent) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        let miner = miner_fee_total(&card.fees.miner_fees);
        let from_amount = if fixes_receive {
            // Invert `to = from - ceil(from * pct) - miner`. Rounding up makes
            // this the most the maker may invoice: `start` asks it for exactly
            // `amount` and refuses an invoice above this.
            let gross = (amount + miner) as u128 * 1_000_000;
            let divisor = 1_000_000u128 - (percent * 10_000.0).round() as u128;
            gross.div_ceil(divisor) as u64
        } else {
            amount
        };
        let (mut own_fee, partner_fee) =
            split_service_fee(from_amount, percent, card.fees.partner_percentage);
        let mut to_amount = from_amount.saturating_sub(own_fee + partner_fee + miner);
        if fixes_receive && to_amount > amount {
            // The maker keeps what the rounded-up input buys beyond the
            // target, so it counts as its fee: `from − to` still adds up.
            own_fee += to_amount - amount;
            to_amount = amount;
        }
        let limits = Limits {
            min: card.limits.minimal,
            max: card.limits.maximal,
        };
        if let Some(refusal) = out_of_limits(&from, &to, from_amount, limits) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        Ok(QuoteAnswer::Quote(Quote {
            protocol: Protocol::BoltzReverse,
            from_asset: from,
            to_asset: to,
            from_amount,
            to_amount,
            fees: Fees {
                maker: own_fee,
                miner,
                partner: partner_fee,
            },
            limits,
            expires_at: self.expires_at(),
            binding: QuoteBinding {
                pair_hash: card.hash,
                invoice: None,
                zero_conf_limit: 0,
                exact_receive: fixes_receive,
            },
        }))
    }

    async fn quote_submarine(
        &self,
        from: Asset,
        to: Asset,
        invoice: String,
    ) -> Result<QuoteAnswer, SwapError> {
        check_address(&invoice, &to, self.env.network, "invoice")?;
        let terms = decode_invoice(&invoice)?;
        check_invoice_unexpired(&terms)?;
        let Some(to_amount) = terms.amount_sat else {
            return Err(SwapError::new(
                SwapErrorCode::InvalidAmount,
                "the invoice carries no amount; a submarine swap needs one",
            ));
        };
        let pairs = self
            .env
            .maker
            .submarine_pairs()
            .await
            .map_err(|e| SwapError::from_core(e, None))?;
        let Some(card): Option<SubmarinePair> =
            pairs.get(from.boltz_symbol()?, to.boltz_symbol()?).cloned()
        else {
            return Ok(QuoteAnswer::Refusal(Refusal {
                message: format!("the maker does not advertise {from} -> {to}"),
                from_asset: from,
                to_asset: to,
                reason: QuoteRefusalReason::PairUnavailable,
                limits: None,
            }));
        };
        let percent = card.fees.percentage;
        if let Some(refusal) = unusable_percentage(&from, &to, percent) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        let miner = card.fees.miner_fees;
        let (from_amount, own_fee, partner_fee) = if from == Asset::BtcLiquid {
            // The maker charges a Liquid deposit on the amount locked.
            let from_amount = deposit_covering(to_amount, miner, percent);
            let fee = from_amount - to_amount - miner;
            let partner = partner_fee_part(fee, from_amount, card.fees.partner_percentage);
            (from_amount, fee - partner, partner)
        } else {
            let (own, partner) =
                split_service_fee(to_amount, percent, card.fees.partner_percentage);
            (to_amount + own + partner + miner, own, partner)
        };
        let limits = Limits {
            min: card.limits.minimal,
            max: card.limits.maximal,
        };
        if let Some(refusal) = out_of_limits(&from, &to, to_amount, limits) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        Ok(QuoteAnswer::Quote(Quote {
            protocol: Protocol::BoltzSubmarine,
            from_asset: from,
            to_asset: to,
            from_amount,
            to_amount,
            fees: Fees {
                maker: own_fee,
                miner,
                partner: partner_fee,
            },
            limits,
            // A quote lasts no longer than the invoice it was priced against
            // stays usable.
            expires_at: self.expires_at().min(
                terms
                    .expires_at
                    .saturating_sub(MIN_INVOICE_VALIDITY.as_secs()),
            ),
            binding: QuoteBinding {
                pair_hash: card.hash,
                invoice: Some(invoice),
                zero_conf_limit: card.limits.maximal_zero_conf,
                exact_receive: false,
            },
        }))
    }

    /// Creates the swap against `quote`, verifies the lockup against our own
    /// key and, for a reverse swap, that its timeout leaves room to confirm
    /// and claim, persists the record, then returns. Nothing is funded or
    /// paid here — that is the caller's step, via [`Swap::action`].
    pub async fn start(&self, quote: &Quote, options: StartOptions) -> Result<Swap, SwapError> {
        if unix_now() > quote.expires_at {
            return Err(SwapError::new(
                SwapErrorCode::QuoteExpired,
                "the quote has expired; ask for a new one",
            ));
        }
        let reverse = quote.protocol == Protocol::BoltzReverse;
        if !matches!(
            quote.protocol,
            Protocol::BoltzReverse | Protocol::BoltzSubmarine
        ) {
            return Err(SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!("{:?} is not started by this layer", quote.protocol),
            ));
        }
        let destination = match (&quote.binding.invoice, &options.destination) {
            (Some(invoice), Some(given)) if given != invoice => {
                return Err(SwapError::new(
                    SwapErrorCode::InvalidDestination,
                    "destination differs from the invoice the quote was priced against",
                ))
            }
            (Some(invoice), _) => invoice.clone(),
            (None, Some(given)) => given.clone(),
            (None, None) => {
                return Err(SwapError::new(
                    SwapErrorCode::InvalidDestination,
                    "destination is required",
                ))
            }
        };
        check_address(
            &destination,
            &quote.to_asset,
            self.env.network,
            "destination",
        )?;
        if !reverse {
            // The quote is the caller's value: the invoice it carries is
            // checked again here rather than trusted to its `expires_at`.
            check_invoice_unexpired(&decode_invoice(&destination)?)?;
            let Some(refund) = &options.refund_address else {
                return Err(SwapError::new(
                    SwapErrorCode::RefundAddressRequired,
                    format!(
                        "a swap from {} needs a refund_address on its chain",
                        quote.from_asset
                    ),
                ));
            };
            check_address(
                refund,
                &quote.from_asset,
                self.env.network,
                "refund_address",
            )?;
        }

        let (from_symbol, to_symbol) = (
            quote.from_asset.boltz_symbol()?,
            quote.to_asset.boltz_symbol()?,
        );

        let swap_index = self.fresh_index().await?;
        let swap_pubkey = self.env.signer.public_key(swap_index).await?;
        // A reverse swap's preimage mixes in fresh random bytes kept on its
        // record, so it never depends on the store's index alone.
        let preimage_salt = reverse.then(|| {
            use bitcoin::hex::DisplayHex;
            crate::util::secrets::rng_32b().to_lower_hex_string()
        });
        let preimage = swap_preimage(
            self.env.signer.as_ref(),
            swap_index,
            preimage_salt.as_deref(),
        )
        .await?;
        let pubkey = bitcoin::PublicKey::new(swap_pubkey);

        let (id, response, zero_conf_limit) = if reverse {
            // The terms the quote was priced on must still be the maker's.
            let pairs = self
                .env
                .maker
                .reverse_pairs()
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            let card = pairs
                .get(from_symbol, to_symbol)
                .filter(|card| card.hash == quote.binding.pair_hash)
                .cloned()
                .ok_or_else(|| {
                    SwapError::new(
                        SwapErrorCode::QuoteExpired,
                        "the pair terms changed since the quote; ask for a new one",
                    )
                })?;
            let request = CreateReverseRequest {
                from: from_symbol.to_string(),
                to: to_symbol.to_string(),
                claim_public_key: pubkey,
                invoice: None,
                invoice_amount: (!quote.binding.exact_receive).then_some(quote.from_amount),
                onchain_amount: quote.binding.exact_receive.then_some(quote.to_amount),
                preimage_hash: Some(preimage.sha256),
                pair_hash: Some(quote.binding.pair_hash.clone()),
                description: None,
                description_hash: None,
                address: None,
                address_signature: None,
                referral_id: None,
                webhook: None,
                claim_fee_output: None,
            };
            let r = self
                .env
                .maker
                .create_reverse(request.clone())
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            // The invoice must carry the amount we asked for, and the payout
            // must be at least what the accepted terms promise.
            r.validate_amounts(&request, Some(&card)).map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!("the maker's response does not match the request: {e:?}"),
                    &r.id,
                )
            })?;
            if r.onchain_amount < quote.to_amount {
                return Err(SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!(
                        "the maker would pay out {} but the quote promised {}",
                        r.onchain_amount, quote.to_amount
                    ),
                    &r.id,
                ));
            }
            if quote.binding.exact_receive {
                // The maker chose the invoice; it may not ask more than the
                // quote said the payer would pay.
                let invoiced = r.invoice_amount_sat().map_err(|e| {
                    SwapError::for_swap(
                        SwapErrorCode::LockupMismatch,
                        format!("the maker's invoice cannot be checked: {e:?}"),
                        &r.id,
                    )
                })?;
                if invoiced > quote.from_amount {
                    return Err(SwapError::for_swap(
                        SwapErrorCode::LockupMismatch,
                        format!(
                            "the maker invoices {invoiced} but the quote said {}",
                            quote.from_amount
                        ),
                        &r.id,
                    ));
                }
            }
            // No address signature was sent, so the invoice has no reason to
            // route a payer on-chain: one carrying a magic routing hint is
            // refused before it is handed out.
            if let Some(invoice) = r.invoice.as_deref() {
                crate::swaps::magic_routing::ensure_no_magic_routing_hint(invoice).map_err(
                    |e| {
                        SwapError::for_swap(
                            SwapErrorCode::LockupMismatch,
                            format!("the maker's invoice is refused: {e:?}"),
                            &r.id,
                        )
                    },
                )?;
            }
            (r.id.clone(), CreateResponse::BoltzReverse(r), None)
        } else {
            // The zero-conf limit kept on the record is the maker's, read from
            // the pair terms the quote was priced on, not the caller's copy.
            let pairs = self
                .env
                .maker
                .submarine_pairs()
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            let card = pairs
                .get(
                    quote.from_asset.boltz_symbol()?,
                    quote.to_asset.boltz_symbol()?,
                )
                .filter(|card| card.hash == quote.binding.pair_hash)
                .cloned()
                .ok_or_else(|| {
                    SwapError::new(
                        SwapErrorCode::QuoteExpired,
                        "the pair terms changed since the quote; ask for a new one",
                    )
                })?;
            let r = self
                .env
                .maker
                .create_submarine(&CreateSubmarineRequest {
                    from: from_symbol.to_string(),
                    to: to_symbol.to_string(),
                    invoice: destination.clone(),
                    refund_public_key: pubkey,
                    pair_hash: Some(quote.binding.pair_hash.clone()),
                    referral_id: None,
                    webhook: None,
                })
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            // We fund exactly what the quote said, never more.
            if r.expected_amount > quote.from_amount {
                return Err(SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!(
                        "the maker asks for {} but the quote said {}",
                        r.expected_amount, quote.from_amount
                    ),
                    &r.id,
                ));
            }
            (
                r.id.clone(),
                CreateResponse::BoltzSubmarine(r),
                Some(card.limits.maximal_zero_conf),
            )
        };
        if !is_plain_id(&id) {
            return Err(SwapError::new(
                SwapErrorCode::MakerRejected,
                format!("the maker returned an unusable swap id: {id}"),
            ));
        }

        let now = unix_now();
        let record = SwapRecord {
            id: id.clone(),
            protocol: quote.protocol,
            network: self.env.network,
            maker_url: self.env.maker_url.clone(),
            from_asset: quote.from_asset.clone(),
            to_asset: quote.to_asset.clone(),
            phase: SwapPhase::Created,
            raw_status: "swap.created".to_string(),
            created_at: now,
            updated_at: now,
            state: SwapState {
                swap_index,
                response,
                destination,
                refund_address: options.refund_address,
                claim_txid: None,
                refund_txid: None,
                pending_claim: None,
                pending_refund: None,
                claim_started: false,
                funded_seen: false,
                zero_conf_limit,
                claim_fee_rate: None,
                preimage_salt,
            },
        };

        // A tree we could not claim or refund has to fail here, before
        // anything is funded — not after. Checked on the record exactly as
        // the store will hold it, so a restart rebuilds the same tree.
        self.env
            .flows
            .verify_lockup(&record, &swap_pubkey, &preimage)
            .map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!("the maker's lockup does not match our key: {e:?}"),
                    &id,
                )
            })?;

        // A reverse swap hands out an invoice to pay; its lockup has to leave
        // time to confirm and be claimed before the maker can take it back.
        // Measured against our own chain client, never the maker's heights.
        if let CreateResponse::BoltzReverse(r) = &record.state.response {
            let chain = DefaultFlows::chain_kind(&record);
            let tip = self
                .env
                .flows
                .lockup_tip_height(&record)
                .await
                .map_err(|e| {
                    SwapError::for_swap(
                        SwapErrorCode::ChainUnreachable,
                        format!(
                            "could not read the {chain:?} tip to check the lockup timeout: {e:?}"
                        ),
                        &id,
                    )
                })?;
            let headroom = reverse_timeout_headroom(chain, self.env.reverse_timeout_headroom);
            r.validate_timeout_headroom(tip, headroom).map_err(|_| {
                SwapError::for_swap(
                    SwapErrorCode::SwapExpired,
                    format!(
                        "the maker's lockup times out at block {}, {} blocks after the tip at {tip}; \
                         paying needs at least {headroom} to confirm and claim, so the invoice was not handed out",
                        r.timeout_block_height,
                        r.timeout_block_height.saturating_sub(tip),
                    ),
                    &id,
                )
            })?;
        }

        // Nor is it handed out while the claim it leads to would be refused
        // for its fee, or while that fee cannot be read.
        if reverse {
            Swap::new(self.env.clone(), record.clone())
                .spend_fee_rate(Spend::Claim, &record)
                .await?;
        }

        // A submarine's lockup is ours to refund: its timeout must still lie
        // ahead, and on mainnet within the fourteen days a refund may wait.
        if let CreateResponse::BoltzSubmarine(r) = &record.state.response {
            let chain = DefaultFlows::chain_kind(&record);
            let tip = self
                .env
                .flows
                .lockup_tip_height(&record)
                .await
                .map_err(|e| {
                    SwapError::for_swap(
                        SwapErrorCode::ChainUnreachable,
                        format!(
                            "could not read the {chain:?} tip to check the refund timeout: {e:?}"
                        ),
                        &id,
                    )
                })?;
            submarine_refund_timeout(self.env.network, chain, r, tip).map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!("the maker's refund timeout is unusable: {e:?}"),
                    &id,
                )
            })?;
        }

        // swap_auth rides in the response, issued once. This write is the one
        // that keeps it, and it never replaces an existing record.
        let created = self
            .env
            .store
            .create(&record)
            .await
            .map_err(|e| SwapError {
                code: SwapErrorCode::StoreFailed,
                message: format!("could not persist swap {}: {}", record.id, e.message),
                swap_id: Some(record.id.clone()),
            })?;
        if !created {
            return Err(SwapError::for_swap(
                SwapErrorCode::MakerRejected,
                "the maker returned a swap id already present in the store",
                &record.id,
            ));
        }
        let swap = Swap::new(self.env.clone(), record);
        swap.persist(|r| r.phase = SwapPhase::AwaitingFunding)
            .await?;
        Ok(swap)
    }

    /// The store's next index that none of its records uses. A counter that
    /// went back, as a store restored or rebuilt around older records leaves
    /// it, is skipped past rather than trusted.
    async fn fresh_index(&self) -> Result<u64, SwapError> {
        let used: std::collections::BTreeSet<u64> = self
            .env
            .store
            .list()
            .await?
            .iter()
            .map(|r| r.state.swap_index)
            .collect();
        for _ in 0..=used.len() {
            let index = self.env.store.next_index().await?;
            if !used.contains(&index) {
                return Ok(index);
            }
        }
        Err(SwapError::new(
            SwapErrorCode::StoreFailed,
            "the store keeps handing out indexes its own records already use",
        ))
    }

    /// A swap this instance or an earlier one started, by id.
    pub async fn swap(&self, id: &str) -> Result<Swap, SwapError> {
        match self.env.store.get(id).await? {
            Some(record) => {
                self.env.validate_record(&record, Some(id))?;
                Ok(Swap::new(self.env.clone(), record))
            }
            None => Err(SwapError::for_swap(
                SwapErrorCode::SwapNotFound,
                format!("no swap {id} in the store"),
                id,
            )),
        }
    }

    /// Picks every non-terminal record out of the store, asks the maker where
    /// each stands, and moves it one step: claims what is claimable, refunds
    /// what is refundable, reports the rest. Call it at startup, before
    /// anything else. It does not wait for funding or confirmations — the
    /// `resumed` handles do, when followed.
    pub async fn resume(&self) -> Result<ResumeReport, SwapError> {
        let mut report = ResumeReport {
            resumed: vec![],
            settled: vec![],
            refunded: vec![],
            failed: vec![],
            errors: vec![],
        };
        for record in self.env.store.list().await? {
            if record.phase.is_terminal() {
                continue;
            }
            let id = record.id.clone();
            if let Err(error) = self.env.validate_record(&record, Some(&id)) {
                report.errors.push(ResumeFailure { id, error });
                continue;
            }
            let swap = Swap::new(self.env.clone(), record);
            let after = match swap.tick().await {
                Ok(after) => after,
                Err(error) => {
                    report.errors.push(ResumeFailure { id, error });
                    continue;
                }
            };
            match after.phase {
                SwapPhase::Settled => report.settled.push(after),
                SwapPhase::Refunded => report.refunded.push(after),
                SwapPhase::Failed => report.failed.push(after),
                _ => report.resumed.push(swap),
            }
        }
        Ok(report)
    }
}

/// Why `pay → receive` is not one this layer routes, and where to go
/// instead. Every route the engine reaches is named, so the refusal is a
/// pointer rather than a dead end.
fn unrouted(pay: &Asset, receive: &Asset) -> String {
    let either = |f: fn(&Asset) -> bool| f(pay) || f(receive);
    if either(|a| a.layer() == Layer::Spark) {
        format!("{pay} -> {receive}: this SDK does not settle on Spark; pay or receive the Lightning side from a Spark wallet instead")
    } else if either(|a| matches!(a, Asset::RgbLightning { .. })) {
        format!("{pay} -> {receive}: RGB over Lightning is served by the KaleidoSwap market API through an RGB Lightning node, not by this SDK")
    } else if either(|a| matches!(a, Asset::RgbOnchain { .. })) {
        format!("{pay} -> {receive} is an RGB swap, which this layer does not route yet; use the rgb or atomic module with an rgb-lib wallet")
    } else if either(|a| a.layer() == Layer::Arkade) {
        format!("{pay} -> {receive} rides the Arkade RFQ corridor, which this layer does not route yet; use the corridor module")
    } else if either(|a| *a == Asset::UsdtLiquid) {
        format!("{pay} -> {receive} needs a caller-funded Liquid spend, which this layer does not route yet; use SwapScript::prepare_liquid_claim")
    } else if pay.layer() != Layer::Lightning
        && receive.layer() != Layer::Lightning
        && pay.layer() != receive.layer()
    {
        format!("{pay} -> {receive} is a chain swap, which this layer does not route yet; use BoltzApiClientV2::post_chain_req")
    } else {
        format!("{pay} -> {receive} is not a route the maker serves")
    }
}

/// A pair card is the maker's input; a fee percentage outside `0..100`
/// cannot be priced and must not reach the arithmetic.
fn unusable_percentage(from: &Asset, to: &Asset, percent: f64) -> Option<Refusal> {
    if percent.is_finite() && (0.0..100.0).contains(&percent) {
        return None;
    }
    Some(Refusal {
        from_asset: from.clone(),
        to_asset: to.clone(),
        reason: QuoteRefusalReason::PairUnavailable,
        limits: None,
        message: format!("the pair card for {from} -> {to} carries an unusable fee percentage"),
    })
}

fn out_of_limits(from: &Asset, to: &Asset, amount: u64, limits: Limits) -> Option<Refusal> {
    let reason = if amount < limits.min {
        QuoteRefusalReason::AmountBelowMin
    } else if amount > limits.max {
        QuoteRefusalReason::AmountAboveMax
    } else {
        return None;
    };
    Some(Refusal {
        from_asset: from.clone(),
        to_asset: to.clone(),
        reason,
        limits: Some(limits),
        message: match reason {
            QuoteRefusalReason::AmountBelowMin => {
                format!("{amount} is below the pair minimum {}", limits.min)
            }
            _ => format!("{amount} is above the pair maximum {}", limits.max),
        },
    })
}

// ---------------------------------------------------------------------------
// Tests: the maker answers from a script of statuses, the chain steps are
// recorded, nothing touches a network.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swaps::signing::KeypairSigner;
    use bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
    use std::sync::Mutex;

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    mod regtest_nodes;
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    mod sim;

    // Hold invoices the signet maker issued (50 000 sat) and a regtest one
    // from lightning-invoice; only amount and prefix matter here.
    const INVOICE_SIGNET_50K: &str = "lntbs500u1p4t29lqdp8ddskcetfv3hhxampwqs8yetkv4e8xefqwdmkzuqnp4qwveczq4f9q9pj47ey3wjdt4vlsk76jreecz4srms75z79feew0m7pp5d9567gdr5ay9yvy38m0lmcz0g4ny2k9m7gu02t5d06d5dxsnx9ussp526y6s8c3x3hhrgusjhtl79jh0x3x022lgywgr2llnqrrxaz3pk6s9qyysgqcqzd8xqrpc8wrms9ewjwqft6a8w585gx2pwmx8vwcm65tvkfq9sr4rp5sul37n947eyzcrdfgmxjxq4z7mwhlrtxmzw7ms8shrl0gu80l49fn7pxtsquc5q2e";
    const INVOICE_REGTEST_100K: &str = "lnbcrt1m1p45n5sqdq6wpshjtt5dpex7at8dqs8getnwspp5ehxumnwdehxumnwdehxumnwdehxumnwdehxumnwdehxumnwdehxssp5gfpyysjzgfpyysjzgfpyysjzgfpyysjzgfpyysjzgfpyysjzgfpq9qrsgqcqzysyt5fzeueg687mkcum4we2pm452clxqdy9l4extcqs84ek4nte3s56s6pmwxhmx4zx3d4k6xsftlphw8ed60xerfchczpw8w8avdn92qpftvz36";

    /// The maker's reclaim of its own lockup ends a reverse swap. It is not
    /// the taker's submarine refund, and `.mempool` is accepted though the
    /// maker does not emit it.
    #[macros::test_all]
    fn a_maker_reclaim_ends_a_reverse_swap_and_leaves_a_submarine_refund_alone() {
        let response: CreateReverseResponse = serde_json::from_value(serde_json::json!({
            "id": "id",
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "lockupAddress": "bcrt1qlockup",
            "refundPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "timeoutBlockHeight": 200,
            "onchainAmount": 1,
        }))
        .unwrap();
        let state = SwapState {
            swap_index: 0,
            response: CreateResponse::BoltzReverse(response),
            destination: "dest".into(),
            refund_address: None,
            claim_txid: None,
            refund_txid: None,
            pending_claim: None,
            pending_refund: None,
            claim_started: false,
            funded_seen: true,
            zero_conf_limit: None,
            claim_fee_rate: None,
            preimage_salt: None,
        };
        for status in [
            "transaction.refunded.confirmed",
            "transaction.refunded.mempool",
        ] {
            assert_eq!(
                map_status(Protocol::BoltzReverse, status, &state).phase,
                SwapPhase::Failed,
                "{status}"
            );
            assert_eq!(
                map_status(Protocol::BoltzSubmarine, status, &state).phase,
                SwapPhase::Funded,
                "{status}"
            );
        }
        assert_eq!(
            map_status(Protocol::BoltzReverse, "transaction.refunded", &state).phase,
            SwapPhase::Refunded
        );
        assert_eq!(
            map_status(Protocol::BoltzReverse, "some.future.state", &state).phase,
            SwapPhase::Funded
        );
    }

    /// A signet invoice for 50 000 sat, signed now, that expires
    /// `expires_in` seconds from now (in the past when negative).
    fn invoice_expiring_in(expires_in: i64) -> String {
        use bitcoin::hashes::{sha256, Hash};
        let now = unix_now() as i64;
        // Backdate the timestamp rather than shorten the expiry, so an
        // expired invoice still carries a real one.
        let issued = (now + expires_in - 3600).max(0) as u64;
        let key = SecretKey::from_slice(&[0x11; 32]).unwrap();
        lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::Signet)
            .description("test".into())
            .payment_hash(sha256::Hash::hash(&issued.to_be_bytes()))
            .payment_secret(lightning_invoice::PaymentSecret([7; 32]))
            .duration_since_epoch(Duration::from_secs(issued))
            .min_final_cltv_expiry_delta(144)
            .amount_milli_satoshis(50_000_000)
            .expiry_time(Duration::from_secs(3600))
            .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string()
    }

    fn fresh_invoice() -> String {
        invoice_expiring_in(3600)
    }

    fn reverse_card() -> ReversePair {
        serde_json::from_value(serde_json::json!({
            "hash": "rev-hash", "rate": 1.0,
            "limits": {"minimal": 10_000, "maximal": 1_000_000},
            "fees": {"percentage": 0.5, "minerFees": {"lockup": 200, "claim": 100}},
        }))
        .unwrap()
    }

    fn submarine_card() -> SubmarinePair {
        serde_json::from_value(serde_json::json!({
            "hash": "sub-hash", "rate": 1.0,
            "limits": {"minimal": 10_000, "maximal": 1_000_000, "maximalZeroConf": 100_000},
            "fees": {"percentage": 0.1, "minerFees": 150},
        }))
        .unwrap()
    }

    #[derive(Default)]
    struct FakeMaker {
        statuses: Mutex<Vec<String>>,
        created: Mutex<Vec<serde_json::Value>>,
        reverse_id: Mutex<String>,
        /// Sats the reverse payout falls short of the quoted one.
        reverse_shortfall: Mutex<u64>,
        /// Overrides the submarine lockup amount the maker asks for.
        submarine_expected: Mutex<Option<u64>>,
        /// Overrides the hash the reverse pair card carries.
        reverse_card_hash: Mutex<Option<String>>,
        /// Overrides the fee percentage the reverse pair card carries.
        reverse_percentage: Mutex<Option<f64>>,
        /// The partner fee the reverse pair card carries, as a keyed card does.
        reverse_partner_percentage: Mutex<Option<f64>>,
        /// Swap ids whose status the maker cannot give.
        unknown_ids: Mutex<Vec<String>>,
        /// Whether the submarine create response accepts zero-conf.
        submarine_zero_conf: Mutex<bool>,
        /// Overrides the BIP21 the submarine create response carries.
        submarine_bip21: Mutex<Option<String>>,
    }

    impl FakeMaker {
        fn script(&self, statuses: &[&str]) {
            *self.statuses.lock().unwrap() = statuses.iter().map(|s| s.to_string()).collect();
        }
    }

    #[macros::async_trait]
    impl MakerApi for FakeMaker {
        async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
            let mut card = reverse_card();
            if let Some(hash) = self.reverse_card_hash.lock().unwrap().clone() {
                card.hash = hash;
            }
            if let Some(percentage) = *self.reverse_percentage.lock().unwrap() {
                card.fees.percentage = percentage;
            }
            card.fees.partner_percentage = *self.reverse_partner_percentage.lock().unwrap();
            Ok(serde_json::from_value(serde_json::json!({
                "BTC": {"L-BTC": card.clone(), "BTC": card}
            }))
            .unwrap())
        }
        async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
            Ok(serde_json::from_value(serde_json::json!({
                "BTC": {"BTC": submarine_card()}, "L-BTC": {"BTC": submarine_card()}
            }))
            .unwrap())
        }
        async fn create_reverse(
            &self,
            req: CreateReverseRequest,
        ) -> Result<CreateReverseResponse, Error> {
            self.created
                .lock()
                .unwrap()
                .push(serde_json::to_value(&req).unwrap());
            let id = self.reverse_id.lock().unwrap().clone();
            Ok(serde_json::from_value(serde_json::json!({
                "id": if id.is_empty() { "rev-1".to_string() } else { id },
                "invoice": INVOICE_SIGNET_50K,
                "swapTree": {
                    "claimLeaf": {"output": "00", "version": 196},
                    "refundLeaf": {"output": "01", "version": 196},
                },
                "lockupAddress": "tlq1lockup",
                "refundPublicKey":
                    "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
                "timeoutBlockHeight": 200,
                "onchainAmount": req
                    .onchain_amount
                    .unwrap_or_else(|| req.invoice_amount.unwrap() - 550)
                    - *self.reverse_shortfall.lock().unwrap(),
                "swapAuth": "secret-auth",
            }))
            .unwrap())
        }
        async fn create_submarine(
            &self,
            req: &CreateSubmarineRequest,
        ) -> Result<CreateSubmarineResponse, Error> {
            self.created
                .lock()
                .unwrap()
                .push(serde_json::to_value(req).unwrap());
            let bip21 = self
                .submarine_bip21
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "bitcoin:tb1qlockup?amount=0.000502".into());
            Ok(serde_json::from_value(serde_json::json!({
                "acceptZeroConf": *self.submarine_zero_conf.lock().unwrap(),
                "address": "tb1qlockup",
                "bip21": bip21,
                "claimPublicKey":
                    "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
                "expectedAmount": self.submarine_expected.lock().unwrap().unwrap_or(50_200),
                "id": "sub-1",
                "swapTree": {
                    "claimLeaf": {"output": "00", "version": 196},
                    "refundLeaf": {"output": "01", "version": 196},
                },
                "timeoutBlockHeight": 200,
                "swapAuth": "secret-auth",
            }))
            .unwrap())
        }
        async fn swap_status(&self, id: &str) -> Result<String, Error> {
            if self.unknown_ids.lock().unwrap().iter().any(|u| u == id) {
                return Err(Error::Generic(format!("the maker does not know {id}")));
            }
            let mut statuses = self.statuses.lock().unwrap();
            if statuses.is_empty() {
                return Err(Error::Generic("script exhausted".into()));
            }
            let status = if statuses.len() > 1 {
                statuses.remove(0)
            } else {
                statuses[0].clone()
            };
            // `!down` scripts one poll the maker does not answer.
            if status == "!down" {
                return Err(Error::HTTPStatusNotSuccess(
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({}),
                ));
            }
            Ok(status)
        }
    }

    #[derive(Default)]
    struct FakeFlows {
        verify: Mutex<Vec<(String, String)>>,
        claim: Mutex<Vec<(String, String)>>,
        refund: Mutex<Vec<(String, String)>>,
        reject_lockup: bool,
        /// The lockup chain's tip. The fake lockups time out at block 200.
        tip: u32,
        chain_down: std::sync::atomic::AtomicBool,
        /// The refund reads as confirmed from this check on (1-based);
        /// `None` never.
        refund_confirms_on: Option<u32>,
        confirm_checks: Mutex<u32>,
        /// A claim the chain has stays out of a block. Claims otherwise
        /// confirm as soon as the chain has them.
        claim_unconfirmed: bool,
        /// Claims fail to build, as a maker that answers the cooperative
        /// request badly and a chain client that cannot list the lockup yet
        /// together make them.
        claim_failures: Mutex<u32>,
        /// Whether an unspent output pays the lockup address.
        lockup_funded: bool,
        /// Refund attempts that fail, as an immature timelock does, before
        /// one goes through.
        refund_failures: Mutex<u32>,
        /// Make those failures permanent: a refund that fails the same way
        /// every time.
        refund_failures_permanent: bool,
        /// Txids broadcast and accepted.
        broadcasts: Mutex<Vec<String>>,
        /// Broadcasts refused before one is accepted.
        broadcast_failures: Mutex<u32>,
        /// What a refused broadcast says; "broadcast refused" when unset.
        broadcast_refusal: Mutex<Option<String>>,
        /// What spends the lockup, as `lockup_spender` reports it.
        spender: Mutex<Option<LockupSpender>>,
        /// Txids the chain has, in the mempool or a block.
        on_chain: Mutex<Vec<String>>,
        /// When set, each broadcast records whether this store already held
        /// the transaction being broadcast.
        observe: Mutex<Option<Arc<MemoryStore>>>,
        saved_before_broadcast: Mutex<Vec<bool>>,
        /// What `fee_estimates` answers; [`FAKE_ESTIMATES`] when unset.
        estimates: Mutex<Option<BTreeMap<u32, f64>>>,
        /// `fee_estimates` fails, as an unreachable Esplora does.
        estimates_down: std::sync::atomic::AtomicBool,
        /// The rate each signed claim or refund was built at, in order.
        rates: Mutex<Vec<f64>>,
        /// The SHA-256 of the preimage each claim was built with, in order.
        claim_preimages: Mutex<Vec<String>>,
    }

    const FAKE_ESTIMATES: [(u32, f64); 3] = [(1, 0.5), (2, 0.3), (6, 0.25)];

    fn pubkey_hex(pubkey: &PublicKey) -> String {
        pubkey.to_string()
    }

    /// What a claim or refund asks of the signer, done for real against a
    /// maker key: a cooperative MuSig2 round and a script-path signature,
    /// each checked.
    async fn exercise_signer(signer: &dyn SpendSigner) -> Result<(), Error> {
        let maker = KeypairSigner::new(key_for(99));
        let session = MusigSession {
            pubkeys: [maker.public_key(), signer.public_key()],
            tweak: [3; 32],
            sighash: [5; 32],
        };
        let ours = signer.musig_nonce(&session).await?;
        let theirs = maker.musig_nonce(&session).await?;
        let their_partial = maker.musig_partial_sign(&session, &theirs, &ours).await?;
        let aggregate = signing::finish_musig(
            signer,
            &session,
            &ours,
            &theirs,
            &their_partial,
            maker.public_key(),
        )
        .await?;
        secp256k1_musig::schnorr::verify(
            &aggregate,
            &session.sighash,
            &session.key_agg_cache()?.agg_pk(),
        )
        .map_err(|e| Error::Generic(format!("aggregate signature: {e}")))?;
        signing::script_path_signature(signer, [6; 32]).await?;
        Ok(())
    }

    /// Pending once, then ready: lets two futures polled together
    /// interleave at the chain step, as a real broadcast would.
    struct YieldOnce(bool);

    impl std::future::Future for YieldOnce {
        type Output = ();
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            if self.0 {
                return std::task::Poll::Ready(());
            }
            self.0 = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }

    #[macros::async_trait]
    impl SwapFlows for FakeFlows {
        fn verify_lockup(
            &self,
            record: &SwapRecord,
            pubkey: &PublicKey,
            _preimage: &Preimage,
        ) -> Result<(), Error> {
            self.verify
                .lock()
                .unwrap()
                .push((record.id.clone(), pubkey_hex(pubkey)));
            if self.reject_lockup {
                return Err(Error::Generic("tree mismatch".into()));
            }
            Ok(())
        }
        async fn fee_estimates(&self, _record: &SwapRecord) -> Result<BTreeMap<u32, f64>, Error> {
            if self
                .estimates_down
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(Error::Generic("fee estimates unreachable".into()));
            }
            Ok(self
                .estimates
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| FAKE_ESTIMATES.into_iter().collect()))
        }
        async fn sign_claim(
            &self,
            record: &SwapRecord,
            signer: &dyn SpendSigner,
            preimage: &Preimage,
            attempt: &ClaimAttempt<'_>,
        ) -> Result<SignedTx, Error> {
            YieldOnce(false).await;
            self.rates.lock().unwrap().push(attempt.fee_sat_per_vb);
            // As a cooperative claim: the preimage goes out with the request.
            attempt.before_reveal().await?;
            self.claim_preimages
                .lock()
                .unwrap()
                .push(preimage.sha256.to_string());
            {
                let mut failures = self.claim_failures.lock().unwrap();
                if *failures > 0 {
                    *failures -= 1;
                    return Err(Error::Protocol("partial signature is invalid".into()));
                }
            }
            exercise_signer(signer).await?;
            self.claim
                .lock()
                .unwrap()
                .push((record.id.clone(), pubkey_hex(&signer.public_key())));
            Ok(SignedTx {
                txid: "claim-txid".into(),
                hex: "claim-hex".into(),
            })
        }
        async fn sign_refund(
            &self,
            record: &SwapRecord,
            signer: &dyn SpendSigner,
            fee_sat_per_vb: f64,
        ) -> Result<SignedTx, Error> {
            YieldOnce(false).await;
            self.rates.lock().unwrap().push(fee_sat_per_vb);
            {
                let mut failures = self.refund_failures.lock().unwrap();
                if *failures > 0 {
                    *failures -= 1;
                    return Err(if self.refund_failures_permanent {
                        Error::Address("the refund address cannot be spent to".into())
                    } else {
                        Error::Locktime("non-final: the timelock has not matured".into())
                    });
                }
            }
            exercise_signer(signer).await?;
            self.refund
                .lock()
                .unwrap()
                .push((record.id.clone(), pubkey_hex(&signer.public_key())));
            Ok(SignedTx {
                txid: "refund-txid".into(),
                hex: "refund-hex".into(),
            })
        }
        async fn broadcast(&self, record: &SwapRecord, tx: &SignedTx) -> Result<(), Error> {
            let observe = self.observe.lock().unwrap().clone();
            if let Some(store) = observe {
                let stored = store.get(&record.id).await.unwrap().unwrap();
                let saved = [stored.state.pending_claim, stored.state.pending_refund]
                    .contains(&Some(tx.clone()));
                self.saved_before_broadcast.lock().unwrap().push(saved);
            }
            {
                let mut failures = self.broadcast_failures.lock().unwrap();
                if *failures > 0 {
                    *failures -= 1;
                    let refusal = self.broadcast_refusal.lock().unwrap().clone();
                    return Err(Error::Generic(
                        refusal.unwrap_or_else(|| "broadcast refused".into()),
                    ));
                }
            }
            self.broadcasts.lock().unwrap().push(tx.txid.clone());
            self.on_chain.lock().unwrap().push(tx.txid.clone());
            Ok(())
        }
        async fn tx_seen(&self, _record: &SwapRecord, tx: &SignedTx) -> Result<bool, Error> {
            if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Generic("connection refused".into()));
            }
            Ok(self.on_chain.lock().unwrap().contains(&tx.txid))
        }
        async fn lockup_spender(
            &self,
            _record: &SwapRecord,
        ) -> Result<Option<LockupSpender>, Error> {
            if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Generic("connection refused".into()));
            }
            Ok(self.spender.lock().unwrap().clone())
        }
        async fn lockup_tip_height(&self, _record: &SwapRecord) -> Result<u32, Error> {
            if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Generic("connection refused".into()));
            }
            Ok(self.tip)
        }
        async fn tx_confirmed(&self, record: &SwapRecord, txid: &str) -> Result<bool, Error> {
            if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Generic("connection refused".into()));
            }
            if record.protocol == Protocol::BoltzReverse {
                return Ok(!self.claim_unconfirmed
                    && self.on_chain.lock().unwrap().iter().any(|t| t == txid));
            }
            let mut checks = self.confirm_checks.lock().unwrap();
            *checks += 1;
            Ok(self.refund_confirms_on.is_some_and(|n| *checks >= n))
        }
        async fn lockup_outputs(&self, record: &SwapRecord) -> Result<LockupOutputs, Error> {
            let spender = self.lockup_spender(record).await?;
            let refunded = self
                .on_chain
                .lock()
                .unwrap()
                .iter()
                .any(|t| t == "refund-txid");
            Ok(LockupOutputs {
                left: self.lockup_funded && spender.is_none() && !refunded,
                taken: spender.is_some_and(|s| !s.pays_swap),
            })
        }
        async fn lockup_unspent(&self, _record: &SwapRecord) -> Result<bool, Error> {
            if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(Error::Generic("connection refused".into()));
            }
            Ok(self.lockup_funded)
        }
    }

    fn key_for(index: u64) -> Keypair {
        let mut bytes = [0u8; 32];
        bytes[31] = (index + 1) as u8;
        Keypair::from_secret_key(&Secp256k1::new(), &SecretKey::from_slice(&bytes).unwrap())
    }

    /// A signer whose keys never leave it: the trait has no way to ask for
    /// one, so it stands for a hardware wallet or a remote signer. It logs
    /// each signing request.
    #[derive(Default)]
    struct FakeSigner {
        nonces: MusigNonces,
        requests: Mutex<Vec<(u64, &'static str)>>,
        /// `sign_schnorr` calls to refuse first, as a locked device would.
        locked_schnorr: Mutex<u32>,
    }

    impl FakeSigner {
        fn log(&self, index: u64, request: &'static str) -> Keypair {
            self.requests.lock().unwrap().push((index, request));
            key_for(index)
        }
        fn requests(&self) -> Vec<(u64, &'static str)> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn core_err(e: Error) -> SwapError {
        SwapError::from_core(e, None)
    }

    #[macros::async_trait]
    impl SwapSigner for FakeSigner {
        async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError> {
            Ok(key_for(index).public_key())
        }
        async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError> {
            Ok(Preimage::from_swap_key(&key_for(index)))
        }
        async fn sign_schnorr(
            &self,
            index: u64,
            sighash: [u8; 32],
        ) -> Result<schnorr::Signature, SwapError> {
            let keys = self.log(index, "sign_schnorr");
            {
                let mut locked = self.locked_schnorr.lock().unwrap();
                if *locked > 0 {
                    *locked -= 1;
                    return Err(SwapError::new(SwapErrorCode::SwapFailed, "device locked"));
                }
            }
            Ok(signing::sign_schnorr(&keys, sighash))
        }
        async fn musig_nonce(
            &self,
            index: u64,
            session: &MusigSession,
        ) -> Result<musig::PublicNonce, SwapError> {
            let keys = self.log(index, "musig_nonce");
            self.nonces.generate(&keys, session).map_err(core_err)
        }
        async fn musig_partial_sign(
            &self,
            index: u64,
            session: &MusigSession,
            our_nonce: &musig::PublicNonce,
            their_nonce: &musig::PublicNonce,
        ) -> Result<musig::PartialSignature, SwapError> {
            let keys = self.log(index, "musig_partial_sign");
            self.nonces
                .sign(&keys, session, our_nonce, their_nonce)
                .map_err(core_err)
        }
    }

    const SPEND_REQUESTS: [&str; 3] = ["musig_nonce", "musig_partial_sign", "sign_schnorr"];

    struct Harness {
        kaleido: KaleidoSwap,
        maker: Arc<FakeMaker>,
        flows: Arc<FakeFlows>,
        store: Arc<MemoryStore>,
        signer: Arc<FakeSigner>,
    }

    fn harness_with(store: Arc<MemoryStore>, flows: FakeFlows) -> Harness {
        harness_with_headroom(store, flows, None)
    }

    fn harness_with_headroom(
        store: Arc<MemoryStore>,
        flows: FakeFlows,
        reverse_timeout_headroom: Option<ReverseTimeoutHeadroom>,
    ) -> Harness {
        harness_with_options(store, flows, |o| {
            o.reverse_timeout_headroom = reverse_timeout_headroom
        })
        .unwrap()
    }

    fn harness_with_options(
        store: Arc<MemoryStore>,
        flows: FakeFlows,
        tweak: impl FnOnce(&mut KaleidoSwapOptions),
    ) -> Result<Harness, SwapError> {
        let maker = Arc::new(FakeMaker::default());
        let flows = Arc::new(flows);
        let signer = Arc::new(FakeSigner::default());
        let mut options = KaleidoSwapOptions {
            network: Network::Signet,
            store: store.clone(),
            signer: signer.clone(),
            maker_url: None,
            api_key: None,
            bitcoin_esplora_url: None,
            liquid_esplora_url: None,
            poll_interval: Some(Duration::from_millis(1)),
            fee_sat_per_vb: None,
            fee_policy: None,
            quote_ttl: None,
            maker_timeout: None,
            reverse_timeout_headroom: None,
        };
        tweak(&mut options);
        let kaleido = KaleidoSwap::with_seams(
            options,
            "https://maker.example/v2".into(),
            maker.clone(),
            flows.clone(),
        )?;
        Ok(Harness {
            kaleido,
            maker,
            flows,
            store,
            signer,
        })
    }

    fn harness() -> Harness {
        harness_with(Arc::new(MemoryStore::new()), FakeFlows::default())
    }

    fn reverse_request(amount: u64) -> QuoteRequest {
        QuoteRequest {
            pay: Asset::BtcLightning,
            receive: Asset::BtcLiquid,
            amount: Amount::Pay(amount),
        }
    }

    fn submarine_request(invoice: &str) -> QuoteRequest {
        QuoteRequest {
            pay: Asset::BtcOnchain,
            receive: Asset::BtcLightning,
            amount: Amount::Invoice(invoice.into()),
        }
    }

    async fn reverse_quote(h: &Harness) -> Quote {
        h.kaleido
            .quote(reverse_request(50_000))
            .await
            .unwrap()
            .quote()
            .unwrap()
    }

    #[macros::async_test_all]
    async fn reverse_quote_prices_from_the_card_and_binds_its_hash() {
        let q = reverse_quote(&harness()).await;
        assert_eq!(q.protocol, Protocol::BoltzReverse);
        assert_eq!(q.from_amount, 50_000);
        assert_eq!(
            q.fees,
            Fees {
                maker: 250,
                miner: 300,
                partner: 0,
            }
        );
        assert_eq!(q.to_amount, 49_450);
        assert_eq!(q.binding.pair_hash, "rev-hash");
    }

    /// A keyed card's `percentage` already includes the partner fee, so the
    /// amounts come from it unchanged; `partnerPercentage` only splits the
    /// line out, and the lines still add up to what the swap costs.
    #[macros::async_test_all]
    async fn a_keyed_card_shows_the_partner_fee_as_its_own_line() {
        let h = harness();
        // 0.5 % maker fee plus a 0.1 % partner fee.
        *h.maker.reverse_percentage.lock().unwrap() = Some(0.6);
        *h.maker.reverse_partner_percentage.lock().unwrap() = Some(0.1);
        let q = reverse_quote(&h).await;
        assert_eq!(
            q.fees,
            Fees {
                maker: 250,
                miner: 300,
                partner: 50,
            }
        );
        assert_eq!(q.to_amount, 49_400);
        assert_eq!(
            q.from_amount - q.to_amount,
            q.fees.maker + q.fees.partner + q.fees.miner
        );
    }

    /// The two lines are rounded the way the maker charges them: the
    /// partner's part floored, the maker's own part rounded up exactly as it is
    /// without a key. Rounding their sum up instead would overstate a keyed
    /// quote by a satoshi more than an anonymous one.
    #[test]
    fn the_service_fee_splits_into_lines_rounded_like_the_maker_charges() {
        // 0.5 % + 0.1 % of 12 345: ceil(61.725) = 62 and floor(12.345) = 12.
        assert_eq!(split_service_fee(12_345, 0.6, Some(0.1)), (62, 12));
        // Without a partner fee the maker's line is the anonymous one.
        assert_eq!(split_service_fee(12_345, 0.5, None), (62, 0));
        assert_eq!(
            split_service_fee(12_345, 0.5, None).0,
            percent_fee(12_345, 0.5)
        );
        // A partner percentage above the card's own is not trusted.
        assert_eq!(split_service_fee(12_345, 0.5, Some(0.6)), (62, 0));
        for bogus in [Some(0.0), Some(-0.1), Some(f64::NAN)] {
            assert_eq!(split_service_fee(50_000, 0.6, bogus), (300, 0), "{bogus:?}");
        }
        // Out-of-range percentages never yield more than the amount, so the
        // quote's additions cannot overflow even without the callers' guard.
        for (percent, partner) in [(150.0, 150.0), (100.0, 100.0), (250.0, 120.0)] {
            let (own, part) = split_service_fee(10_000, percent, Some(partner));
            assert!(part <= 10_000, "{percent}/{partner}: {part}");
            assert!(own.checked_add(part).is_some(), "{percent}/{partner}");
        }
    }

    #[macros::async_test_all]
    async fn a_receive_amount_inverts_the_fee_formula() {
        let h = harness();
        let q = h
            .kaleido
            .quote(QuoteRequest {
                amount: Amount::Receive(49_450),
                ..reverse_request(0)
            })
            .await
            .unwrap()
            .quote()
            .unwrap();
        assert!(q.to_amount >= 49_450, "{}", q.to_amount);
        assert!(q.from_amount - 50_000 <= 1, "{}", q.from_amount);
    }

    #[macros::async_test_all]
    async fn refusals_are_values() {
        let h = harness();
        let below = h
            .kaleido
            .quote(reverse_request(1))
            .await
            .unwrap()
            .quote()
            .unwrap_err();
        assert_eq!(below.reason, QuoteRefusalReason::AmountBelowMin);
        assert_eq!(
            below.limits,
            Some(Limits {
                min: 10_000,
                max: 1_000_000
            })
        );

        // Every route the engine reaches but this layer does not is refused
        // with a pointer to where it lives.
        let rgb = "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd".to_string();
        for (pay, receive, says) in [
            (Asset::BtcArkade, Asset::BtcLightning, "Arkade"),
            (Asset::BtcLightning, Asset::UsdtLiquid, "Liquid spend"),
            (Asset::BtcOnchain, Asset::BtcLiquid, "chain swap"),
            (
                Asset::BtcLightning,
                Asset::RgbOnchain {
                    contract_id: rgb.clone(),
                },
                "RGB swap",
            ),
            (
                Asset::BtcOnchain,
                Asset::RgbOnchain {
                    contract_id: rgb.clone(),
                },
                "RGB swap",
            ),
            (
                Asset::BtcLightning,
                Asset::RgbLightning { contract_id: rgb },
                "RGB over Lightning",
            ),
            (Asset::BtcSpark, Asset::BtcLiquid, "Spark"),
            (Asset::BtcLightning, Asset::BtcLightning, "not a route"),
        ] {
            let refusal = h
                .kaleido
                .quote(QuoteRequest {
                    pay: pay.clone(),
                    receive: receive.clone(),
                    amount: Amount::Pay(50_000),
                })
                .await
                .unwrap()
                .quote()
                .unwrap_err();
            assert_eq!(refusal.reason, QuoteRefusalReason::PairUnavailable);
            assert_eq!((refusal.from_asset, refusal.to_asset), (pay, receive));
            assert!(refusal.message.contains(says), "{}", refusal.message);
        }
    }

    #[macros::async_test_all]
    async fn the_amount_must_be_the_kind_the_route_is_priced_by() {
        let h = harness();
        let invoice_from_lightning = h
            .kaleido
            .quote(QuoteRequest {
                amount: Amount::Invoice(INVOICE_SIGNET_50K.into()),
                ..reverse_request(0)
            })
            .await
            .unwrap_err();
        assert_eq!(invoice_from_lightning.code, SwapErrorCode::InvalidAmount);

        let amount_to_lightning = h
            .kaleido
            .quote(QuoteRequest {
                amount: Amount::Receive(50_000),
                ..submarine_request("")
            })
            .await
            .unwrap_err();
        assert_eq!(amount_to_lightning.code, SwapErrorCode::InvalidDestination);
    }

    #[macros::async_test_all]
    async fn an_expired_invoice_is_refused_locally_and_bounds_the_quote() {
        let h = harness();
        let err = h
            .kaleido
            .quote(submarine_request(&invoice_expiring_in(-60)))
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::InvoiceExpired, "{}", err.message);

        // So is one with less than the minimum validity left.
        let margin = MIN_INVOICE_VALIDITY.as_secs() as i64;
        let err = h
            .kaleido
            .quote(submarine_request(&invoice_expiring_in(margin - 60)))
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::InvoiceExpired, "{}", err.message);

        // A quote lasts no longer than its invoice stays usable.
        let q = h
            .kaleido
            .quote(submarine_request(&invoice_expiring_in(margin + 120)))
            .await
            .unwrap()
            .quote()
            .unwrap();
        assert!(q.expires_at <= unix_now() + 120, "{}", q.expires_at);

        // `start` reads the invoice itself, not only the quote's expiry.
        let stale = Quote {
            binding: QuoteBinding {
                invoice: Some(invoice_expiring_in(-60)),
                ..q.binding.clone()
            },
            ..q
        };
        let err = h
            .kaleido
            .start(
                &stale,
                StartOptions {
                    refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::InvoiceExpired, "{}", err.message);
        assert!(
            h.maker.created.lock().unwrap().is_empty(),
            "nothing reached the maker"
        );
        assert_eq!(
            serde_json::to_value(SwapErrorCode::InvoiceExpired).unwrap(),
            "INVOICE_EXPIRED"
        );
    }

    #[test]
    fn a_liquid_deposit_is_the_smallest_one_that_covers_the_invoice() {
        // Amounts a KaleidoSwap maker asked for at 0.35 % and 500 sat.
        for (invoice, deposit) in [
            (50_000, 50_677),
            (60_000, 60_712),
            (60_001, 60_713),
            (75_123, 75_888),
            (100_000, 100_852),
        ] {
            assert_eq!(deposit_covering(invoice, 500, 0.35), deposit);
        }
        let net = |deposit: u64, rate: u64| deposit - deposit * rate / 1_000_000;
        for (percent, rate) in [
            (0.0, 0),
            (0.1, 1_000),
            (0.35, 3_500),
            (0.9, 9_000),
            (50.0, 500_000),
        ] {
            for target in 1_000..3_000 {
                let deposit = deposit_covering(target, 150, percent);
                assert!(net(deposit, rate) >= target + 150, "{percent} {target}");
                assert!(net(deposit - 1, rate) < target + 150, "{percent} {target}");
            }
        }
        assert_eq!(deposit_covering(u64::MAX, 500, 99.0), u64::MAX);
    }

    #[macros::async_test_all]
    async fn a_liquid_submarine_is_priced_on_the_deposit() {
        let h = harness();
        let mut request = submarine_request(&fresh_invoice());
        request.pay = Asset::BtcLiquid;
        let q = h.kaleido.quote(request).await.unwrap().quote().unwrap();
        assert_eq!(q.to_amount, 50_000);
        // 0.1 % of 50 200, where the invoice alone gives 50.
        assert_eq!(q.from_amount, 50_200);
        assert_eq!(
            q.from_amount - q.to_amount,
            q.fees.maker + q.fees.partner + q.fees.miner
        );
    }

    #[macros::async_test_all]
    async fn submarine_is_priced_against_the_invoice_and_checks_its_network() {
        let h = harness();
        let invoice = fresh_invoice();
        let q = h
            .kaleido
            .quote(submarine_request(&invoice))
            .await
            .unwrap()
            .quote()
            .unwrap();
        assert_eq!(q.protocol, Protocol::BoltzSubmarine);
        assert_eq!(q.to_amount, 50_000);
        assert_eq!(q.from_amount, 50_000 + 50 + 150);
        assert_eq!(q.binding.invoice.as_deref(), Some(invoice.as_str()));

        let wrong = h
            .kaleido
            .quote(submarine_request(INVOICE_REGTEST_100K))
            .await
            .unwrap_err();
        assert_eq!(wrong.code, SwapErrorCode::WrongNetworkAddress);
    }

    #[macros::async_test_all]
    async fn start_validates_verifies_and_persists_before_returning() {
        let h = harness();
        let q = reverse_quote(&h).await;

        let wrong = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("ex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j20sf6s5".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(wrong.code, SwapErrorCode::WrongNetworkAddress);
        // A right-looking prefix is not an address.
        let malformed = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1qnotanaddress".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(malformed.code, SwapErrorCode::InvalidDestination);
        let none = h
            .kaleido
            .start(&q, StartOptions::default())
            .await
            .unwrap_err();
        assert_eq!(none.code, SwapErrorCode::InvalidDestination);
        assert!(
            h.maker.created.lock().unwrap().is_empty(),
            "nothing reached the maker"
        );

        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(swap.id(), "rev-1");
        assert_eq!(swap.phase(), SwapPhase::AwaitingFunding);
        assert_eq!(swap.action().invoice.as_deref(), Some(INVOICE_SIGNET_50K));
        assert_eq!(
            *h.flows.verify.lock().unwrap(),
            vec![("rev-1".to_string(), pubkey_hex(&key_for(0).public_key()))]
        );

        let req = h.maker.created.lock().unwrap()[0].clone();
        assert_eq!(req["from"], "BTC");
        assert_eq!(req["to"], "L-BTC");
        assert_eq!(req["invoiceAmount"], 50_000);
        assert_eq!(req["pairHash"], "rev-hash");
        assert_eq!(req["claimPublicKey"], pubkey_hex(&key_for(0).public_key()));

        let record = h.store.get("rev-1").await.unwrap().unwrap();
        assert_eq!(record.phase, SwapPhase::AwaitingFunding);
        assert_eq!(record.state.swap_index, 0);
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["state"]["response"]["swapAuth"], "secret-auth");
        assert_eq!(json["state"]["response"]["onchainAmount"], 49_450);
        assert_eq!(json["network"], "signet");
        // The record round-trips through JSON unchanged.
        let back: SwapRecord = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
    }

    #[macros::async_test_all]
    async fn a_lockup_that_does_not_match_our_key_never_reaches_the_store() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                reject_lockup: true,
                ..Default::default()
            },
        );
        let q = reverse_quote(&h).await;
        let err = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::LockupMismatch);
        assert!(h.store.get("rev-1").await.unwrap().is_none());
    }

    #[macros::async_test_all]
    async fn a_reverse_lockup_too_close_to_its_timeout_is_never_handed_out() {
        // L-BTC needs 120 blocks of headroom; the fake lockup times out at 200.
        for (flows, code) in [
            (
                FakeFlows {
                    tip: 81,
                    ..Default::default()
                },
                SwapErrorCode::SwapExpired,
            ),
            (
                FakeFlows {
                    chain_down: true.into(),
                    ..Default::default()
                },
                SwapErrorCode::ChainUnreachable,
            ),
        ] {
            let store = Arc::new(MemoryStore::new());
            let h = harness_with(store.clone(), flows);
            let q = reverse_quote(&h).await;
            let err = h
                .kaleido
                .start(
                    &q,
                    StartOptions {
                        destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, code, "{}", err.message);
            assert!(err.swap_id.is_some());
            assert!(store.list().await.unwrap().is_empty(), "nothing persisted");
        }

        // Exactly enough headroom is not enough; one block more is.
        let at_edge = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                tip: 80,
                ..Default::default()
            },
        );
        let q = reverse_quote(&at_edge).await;
        let err = at_edge
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapExpired);
        let roomy = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                tip: 79,
                ..Default::default()
            },
        );
        let q = reverse_quote(&roomy).await;
        roomy
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    #[macros::async_test_all]
    async fn the_reverse_timeout_headroom_can_be_overridden_down_to_its_floor() {
        // The fake L-BTC lockup times out at block 200; the default needs 120
        // blocks left, so a tip of 100 is refused by default.
        let start_at = |tip: u32, headroom: Option<ReverseTimeoutHeadroom>| async move {
            let h = harness_with_headroom(
                Arc::new(MemoryStore::new()),
                FakeFlows {
                    tip,
                    ..Default::default()
                },
                headroom,
            );
            let q = reverse_quote(&h).await;
            h.kaleido
                .start(
                    &q,
                    StartOptions {
                        destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                        ..Default::default()
                    },
                )
                .await
                .map(|_| ())
                .map_err(|e| e.code)
        };
        assert_eq!(start_at(100, None).await, Err(SwapErrorCode::SwapExpired));
        let liquid = |blocks| {
            Some(ReverseTimeoutHeadroom {
                liquid_blocks: Some(blocks),
                ..Default::default()
            })
        };
        assert_eq!(start_at(100, liquid(90)).await, Ok(()));
        assert_eq!(
            start_at(110, liquid(90)).await,
            Err(SwapErrorCode::SwapExpired)
        );
        // An override for the other chain leaves this one at its default.
        let bitcoin = Some(ReverseTimeoutHeadroom {
            bitcoin_blocks: Some(1),
            ..Default::default()
        });
        assert_eq!(
            start_at(100, bitcoin).await,
            Err(SwapErrorCode::SwapExpired)
        );
        // Below one and a half times the claim margin (90 on Liquid) is
        // raised to it.
        assert_eq!(start_at(109, liquid(1)).await, Ok(()));
        assert_eq!(
            start_at(110, liquid(1)).await,
            Err(SwapErrorCode::SwapExpired)
        );

        use crate::swaps::ClaimPolicy;
        let bitcoin_chain = ChainKind::Bitcoin(BitcoinChain::BitcoinSignet);
        assert_eq!(
            reverse_timeout_headroom(bitcoin_chain, ReverseTimeoutHeadroom::default()),
            2 * ClaimPolicy::BITCOIN_SAFETY_MARGIN_BLOCKS
        );
        let wire: ReverseTimeoutHeadroom =
            serde_json::from_value(serde_json::json!({"liquidBlocks": 90})).unwrap();
        assert_eq!(wire.liquid_blocks, Some(90));
        assert!(serde_json::from_value::<ReverseTimeoutHeadroom>(
            serde_json::json!({"liquid": 90})
        )
        .is_err());
    }

    #[macros::async_test_all]
    async fn each_swap_takes_a_fresh_index_and_expired_quotes_are_refused() {
        let h = harness();
        let q = reverse_quote(&h).await;
        let dest = || StartOptions {
            destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
            ..Default::default()
        };
        h.kaleido.start(&q, dest()).await.unwrap();
        *h.maker.reverse_id.lock().unwrap() = "rev-2".into();
        h.kaleido.start(&q, dest()).await.unwrap();
        let keys: Vec<String> = h
            .maker
            .created
            .lock()
            .unwrap()
            .iter()
            .map(|c| c["claimPublicKey"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            keys,
            vec![
                pubkey_hex(&key_for(0).public_key()),
                pubkey_hex(&key_for(1).public_key())
            ]
        );

        let expired = Quote { expires_at: 0, ..q };
        let err = h.kaleido.start(&expired, dest()).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::QuoteExpired);
    }

    #[macros::async_test_all]
    async fn start_keeps_the_first_record_for_an_existing_id() {
        let h = harness();
        let first = started_reverse(&h).await.record();
        let q = reverse_quote(&h).await;
        let err = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::MakerRejected);
        let stored = h.store.get("rev-1").await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(stored).unwrap(),
            serde_json::to_value(first).unwrap()
        );
    }

    #[macros::async_test_all]
    async fn concurrent_starts_create_one_record() {
        let h = harness();
        let q = reverse_quote(&h).await;
        let destination = || StartOptions {
            destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
            ..Default::default()
        };
        let (first, second) = futures_util::future::join(
            h.kaleido.start(&q, destination()),
            h.kaleido.start(&q, destination()),
        )
        .await;
        assert_eq!(first.is_ok() as u8 + second.is_ok() as u8, 1);
        let refused = first.err().or_else(|| second.err()).unwrap();
        assert_eq!(refused.code, SwapErrorCode::MakerRejected);
        let records = h.store.list().await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].phase, SwapPhase::AwaitingFunding);
    }

    #[macros::async_test_all]
    async fn stored_records_stay_with_their_origin_and_network() {
        let h = harness();
        let swap = started_reverse(&h).await;
        let mut record = swap.record();

        record.maker_url = "https://MAKER.example:443/v2/".into();
        h.store.put(&record).await.unwrap();
        h.kaleido.swap("rev-1").await.unwrap();
        swap.reload().await.unwrap();

        record.maker_url = "https://maker.example/another/base".into();
        h.store.put(&record).await.unwrap();
        assert_eq!(
            swap.reload().await.unwrap_err().code,
            SwapErrorCode::StoreFailed
        );

        record.maker_url = "https://other.example/v2".into();
        h.store.put(&record).await.unwrap();
        assert_eq!(
            swap.reload().await.unwrap_err().code,
            SwapErrorCode::StoreFailed
        );
        assert_eq!(
            h.kaleido.swap("rev-1").await.unwrap_err().code,
            SwapErrorCode::StoreFailed
        );

        record.maker_url = "https://maker.example/v2".into();
        record.network = Network::Regtest;
        h.store.put(&record).await.unwrap();
        let report = h.kaleido.resume().await.unwrap();
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].error.code, SwapErrorCode::StoreFailed);
        assert!(report.resumed.is_empty());
    }

    /// The preimage hash each reverse create sent, in order.
    fn created_preimage_hashes(maker: &FakeMaker) -> Vec<String> {
        maker
            .created
            .lock()
            .unwrap()
            .iter()
            .map(|c| c["preimageHash"].as_str().unwrap().to_string())
            .collect()
    }

    #[macros::async_test_all]
    async fn reverse_swaps_on_one_index_get_distinct_preimages() {
        // Two stores that both start at index 0 under one signer.
        let dest = || StartOptions {
            destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
            ..Default::default()
        };
        let (a, b) = (harness(), harness());
        let swap_a = a
            .kaleido
            .start(&reverse_quote(&a).await, dest())
            .await
            .unwrap();
        let swap_b = b
            .kaleido
            .start(&reverse_quote(&b).await, dest())
            .await
            .unwrap();
        assert_eq!(swap_a.record().state.swap_index, 0);
        assert_eq!(swap_b.record().state.swap_index, 0);

        let hash_a = created_preimage_hashes(&a.maker).remove(0);
        let hash_b = created_preimage_hashes(&b.maker).remove(0);
        let unsalted = Preimage::from_swap_key(&key_for(0)).sha256.to_string();
        assert_ne!(hash_a, hash_b);
        assert_ne!(hash_a, unsalted);
        assert_ne!(hash_b, unsalted);

        // The salt is kept on the record, and the claim is built with the
        // preimage whose hash the maker was given.
        let salt = swap_a.record().state.preimage_salt.clone().unwrap();
        assert_eq!(salt.len(), 64);
        assert_eq!(
            a.store.list().await.unwrap()[0].state.preimage_salt,
            Some(salt)
        );
        a.maker.script(&["transaction.confirmed"]);
        swap_a.tick().await.unwrap();
        assert_eq!(*a.flows.claim_preimages.lock().unwrap(), vec![hash_a]);
    }

    #[macros::async_test_all]
    async fn a_reverse_record_without_a_salt_claims_with_the_signers_preimage() {
        // A record written before the salt was kept.
        let h = harness();
        let q = reverse_quote(&h).await;
        let started = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut record = started.record();
        record.state.preimage_salt = None;
        let json = serde_json::to_value(&record).unwrap();
        assert!(json["state"].get("preimageSalt").is_none());
        h.store
            .put(&serde_json::from_value(json).unwrap())
            .await
            .unwrap();

        let swap = h.kaleido.swap(&record.id).await.unwrap();
        h.maker.script(&["transaction.confirmed"]);
        swap.tick().await.unwrap();
        assert_eq!(
            *h.flows.claim_preimages.lock().unwrap(),
            vec![Preimage::from_swap_key(&key_for(0)).sha256.to_string()]
        );
    }

    #[macros::async_test_all]
    async fn an_unreadable_preimage_salt_stops_the_claim() {
        let h = harness();
        let q = reverse_quote(&h).await;
        let started = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut record = started.record();
        record.state.preimage_salt = Some("not hex".into());
        h.store.put(&record).await.unwrap();

        let swap = h.kaleido.swap(&record.id).await.unwrap();
        h.maker.script(&["transaction.confirmed"]);
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::StoreFailed, "{err}");
        assert!(h.flows.claim_preimages.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn a_submarine_record_has_no_preimage_salt() {
        let h = harness();
        let swap = started_submarine(&h).await;
        assert_eq!(swap.record().state.preimage_salt, None);
    }

    #[macros::async_test_all]
    async fn start_checks_the_create_response_against_the_quote() {
        let dest = || StartOptions {
            destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
            ..Default::default()
        };

        // A payout below what the accepted terms promise.
        let h = harness();
        let q = reverse_quote(&h).await;
        *h.maker.reverse_shortfall.lock().unwrap() = 1;
        let err = h.kaleido.start(&q, dest()).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
        assert!(h.store.list().await.unwrap().is_empty());

        // An invoice for a different amount than was requested: the stub
        // always answers with a 50 000 sat invoice.
        let h = harness();
        let q = h
            .kaleido
            .quote(reverse_request(40_000))
            .await
            .unwrap()
            .quote()
            .unwrap();
        let err = h.kaleido.start(&q, dest()).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
        assert!(h.store.list().await.unwrap().is_empty());

        // A pair whose terms moved since the quote is not created against.
        let h = harness();
        let q = reverse_quote(&h).await;
        *h.maker.reverse_card_hash.lock().unwrap() = Some("other-hash".into());
        let err = h.kaleido.start(&q, dest()).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::QuoteExpired);
        assert!(
            h.maker.created.lock().unwrap().is_empty(),
            "nothing was created"
        );

        // A submarine lockup larger than the quoted amount.
        let h = harness();
        let q = h
            .kaleido
            .quote(submarine_request(&fresh_invoice()))
            .await
            .unwrap()
            .quote()
            .unwrap();
        *h.maker.submarine_expected.lock().unwrap() = Some(q.from_amount + 1);
        let refund = StartOptions {
            refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
            ..Default::default()
        };
        let err = h.kaleido.start(&q, refund).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
        assert!(h.store.list().await.unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn a_failed_reverse_swap_is_failed_not_refundable() {
        let h = harness();
        let q = reverse_quote(&h).await;
        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        h.maker
            .script(&["transaction.mempool", "invoice.failedToPay"]);
        let mut seen = vec![];
        let err = swap.watch(|p| seen.push(p)).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
        assert_eq!(seen, vec![SwapPhase::Funded, SwapPhase::Failed]);
        assert!(h.flows.refund.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn one_swap_the_maker_cannot_report_does_not_stop_the_others() {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        let q = reverse_quote(&first).await;
        let dest = || StartOptions {
            destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
            ..Default::default()
        };
        *first.maker.reverse_id.lock().unwrap() = "a-pruned".into();
        first.kaleido.start(&q, dest()).await.unwrap();
        *first.maker.reverse_id.lock().unwrap() = "b-claimable".into();
        first.kaleido.start(&q, dest()).await.unwrap();

        let second = harness_with(store.clone(), FakeFlows::default());
        second
            .maker
            .unknown_ids
            .lock()
            .unwrap()
            .push("a-pruned".into());
        second.maker.script(&["transaction.confirmed"]);
        let report = second.kaleido.resume().await.unwrap();
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].id, "a-pruned");
        assert_eq!(report.resumed.len(), 1);
        assert_eq!(report.resumed[0].id(), "b-claimable");
        assert_eq!(
            second.flows.claim.lock().unwrap().len(),
            1,
            "the claimable swap was claimed"
        );
        assert!(
            store.get("a-pruned").await.unwrap().is_some(),
            "the unreadable one stays in the store"
        );
    }

    #[macros::async_test_all]
    async fn a_fixed_receive_amount_is_asked_of_the_maker_exactly() {
        let h = harness();
        let q = h
            .kaleido
            .quote(QuoteRequest {
                amount: Amount::Receive(49_450),
                ..reverse_request(0)
            })
            .await
            .unwrap()
            .quote()
            .unwrap();
        assert!(q.binding.exact_receive);
        assert_eq!(q.to_amount, 49_450);
        assert_eq!(q.from_amount, 50_000);
        h.kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let created = h.maker.created.lock().unwrap().last().cloned().unwrap();
        assert_eq!(created["onchainAmount"], 49_450);
        assert!(created.get("invoiceAmount").is_none(), "{created}");

        // A pay-side quote still fixes the invoice.
        let q = reverse_quote(&h).await;
        assert!(!q.binding.exact_receive);
    }

    #[macros::async_test_all]
    async fn a_fixed_receive_amount_refuses_an_invoice_above_the_quote() {
        let h = harness();
        // 49_449 is quoted at 49_999; the maker invoices 50_000 for it.
        let q = h
            .kaleido
            .quote(QuoteRequest {
                amount: Amount::Receive(49_449),
                ..reverse_request(0)
            })
            .await
            .unwrap()
            .quote()
            .unwrap();
        assert_eq!(q.from_amount, 49_999);
        let err = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
        assert!(h.store.list().await.unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn a_pair_card_with_an_unusable_percentage_is_refused_not_priced() {
        let h = harness();
        for percentage in [100.0, 250.0, -1.0] {
            *h.maker.reverse_percentage.lock().unwrap() = Some(percentage);
            let refusal = h
                .kaleido
                .quote(QuoteRequest {
                    amount: Amount::Receive(50_000),
                    ..reverse_request(0)
                })
                .await
                .unwrap()
                .quote()
                .unwrap_err();
            assert_eq!(
                refusal.reason,
                QuoteRefusalReason::PairUnavailable,
                "{percentage}"
            );
        }
    }

    #[macros::async_test_all]
    async fn a_maker_supplied_id_that_is_not_a_plain_token_is_refused() {
        let h = harness();
        let q = reverse_quote(&h).await;
        *h.maker.reverse_id.lock().unwrap() = "../x".into();
        let err = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::MakerRejected);
        assert!(h.store.list().await.unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn reverse_runs_to_settled_and_claims_once_on_confirmation() {
        let h = harness();
        let q = reverse_quote(&h).await;
        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        h.maker.script(&[
            "swap.created",
            "transaction.mempool",
            "transaction.confirmed",
            "transaction.confirmed", // still reported after our claim broadcast
            "invoice.settled",
        ]);
        let mut seen = vec![];
        let done = swap.watch(|p| seen.push(p)).await.unwrap();
        assert_eq!(
            seen,
            vec![
                SwapPhase::Funded,
                SwapPhase::Locked,
                SwapPhase::Claiming,
                SwapPhase::Settled
            ]
        );
        assert_eq!(h.flows.claim.lock().unwrap().len(), 1);
        assert_eq!(done.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(
            h.store.get("rev-1").await.unwrap().unwrap().phase,
            SwapPhase::Settled
        );
    }

    #[macros::async_test_all]
    async fn a_signer_that_keeps_its_key_claims_a_reverse_swap() {
        let h = harness();
        let swap = started_reverse(&h).await;
        assert!(h.signer.requests().is_empty());
        h.maker.script(&[
            "transaction.mempool",
            "transaction.confirmed",
            "transaction.confirmed",
            "invoice.settled",
        ]);
        let done = swap.settled().await.unwrap();
        assert_eq!(done.phase, SwapPhase::Settled);
        let index = done.state.swap_index;
        assert_eq!(
            h.signer.requests(),
            SPEND_REQUESTS.map(|r| (index, r)).to_vec()
        );
        assert_eq!(
            *h.flows.claim.lock().unwrap(),
            vec![(
                "rev-1".to_string(),
                pubkey_hex(&key_for(index).public_key())
            )]
        );
    }

    #[macros::async_test_all]
    async fn a_signer_that_keeps_its_key_refunds_a_submarine_swap() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                refund_confirms_on: Some(2),
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        assert!(h.signer.requests().is_empty());
        h.maker
            .script(&["transaction.mempool", "invoice.failedToPay"]);
        let err = swap.settled().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
        assert_eq!(swap.phase(), SwapPhase::Refunded);
        let index = swap.record().state.swap_index;
        assert_eq!(
            h.signer.requests(),
            SPEND_REQUESTS.map(|r| (index, r)).to_vec()
        );
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
    }

    #[macros::async_test_all]
    async fn a_signer_that_refuses_fails_the_spend_with_its_reason() {
        struct Refusing;
        fn locked() -> SwapError {
            SwapError::new(SwapErrorCode::Aborted, "device locked")
        }
        #[macros::async_trait]
        impl SwapSigner for Refusing {
            async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError> {
                Ok(key_for(index).public_key())
            }
            async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError> {
                Ok(Preimage::from_swap_key(&key_for(index)))
            }
            async fn sign_schnorr(
                &self,
                _index: u64,
                _sighash: [u8; 32],
            ) -> Result<schnorr::Signature, SwapError> {
                Err(locked())
            }
            async fn musig_nonce(
                &self,
                _index: u64,
                _session: &MusigSession,
            ) -> Result<musig::PublicNonce, SwapError> {
                Err(locked())
            }
            async fn musig_partial_sign(
                &self,
                _index: u64,
                _session: &MusigSession,
                _our_nonce: &musig::PublicNonce,
                _their_nonce: &musig::PublicNonce,
            ) -> Result<musig::PartialSignature, SwapError> {
                Err(locked())
            }
        }
        let h = harness();
        let record = started_reverse(&h).await.record();
        let indexed = IndexedSigner::new(&Refusing, record.state.swap_index)
            .await
            .unwrap();
        let err = h
            .flows
            .sign_claim(
                &record,
                &indexed,
                &Preimage::from_swap_key(&key_for(0)),
                &ClaimAttempt {
                    fee_sat_per_vb: 1.0,
                    preimage_out: false.into(),
                    swap: None,
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("device locked"), "{err}");
        assert!(h.flows.claim.lock().unwrap().is_empty());
        let coded = SwapError::from_core(err, Some(&record.id));
        assert_eq!(coded.code, SwapErrorCode::Aborted);
        assert_eq!(coded.swap_id.as_deref(), Some(record.id.as_str()));
    }

    #[macros::async_test_all]
    async fn a_refund_the_signer_refuses_once_is_retried_not_failed() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                refund_confirms_on: Some(2),
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        *h.signer.locked_schnorr.lock().unwrap() = 1;
        h.maker
            .script(&["transaction.mempool", "invoice.failedToPay"]);
        let err = swap.settled().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
        assert_eq!(swap.phase(), SwapPhase::Refunded);
        let schnorr = h
            .signer
            .requests()
            .iter()
            .filter(|(_, r)| *r == "sign_schnorr")
            .count();
        assert_eq!(schnorr, 2);
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
    }

    #[macros::async_test_all]
    async fn settled_rejects_with_the_terminal_reason() {
        let h = harness();
        let q = reverse_quote(&h).await;
        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        h.maker.script(&["swap.created", "swap.expired"]);
        let err = swap.settled().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapExpired);
        assert_eq!(err.swap_id.as_deref(), Some("rev-1"));
        assert!(
            h.flows.refund.lock().unwrap().is_empty(),
            "a reverse swap has nothing of ours to refund"
        );
    }

    #[macros::async_test_all]
    async fn submarine_funding_then_a_failed_payment_refunds_on_its_own() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                refund_confirms_on: Some(2),
                ..Default::default()
            },
        );
        let q = h
            .kaleido
            .quote(submarine_request(&fresh_invoice()))
            .await
            .unwrap()
            .quote()
            .unwrap();

        let none = h
            .kaleido
            .start(&q, StartOptions::default())
            .await
            .unwrap_err();
        assert_eq!(none.code, SwapErrorCode::RefundAddressRequired);
        let wrong = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(wrong.code, SwapErrorCode::WrongNetworkAddress);
        let malformed = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("tb1qnotanaddress".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(malformed.code, SwapErrorCode::InvalidDestination);

        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            swap.action(),
            SwapAction {
                funding_address: Some("tb1qlockup".into()),
                funding_amount: Some(50_200),
                bip21: Some("bitcoin:tb1qlockup?amount=0.000502".into()),
                zero_conf_limit: Some(0),
                invoice: None,
            }
        );
        assert_eq!(
            h.maker.created.lock().unwrap()[0]["invoice"],
            q.binding.invoice.clone().unwrap()
        );

        // A submarine maker never reports a refund: it stays at the status
        // that made the swap refundable. The refund ends the swap once the
        // chain client sees it confirmed.
        h.maker
            .script(&["transaction.mempool", "invoice.failedToPay"]);
        let mut seen = vec![];
        let err = swap.watch(|p| seen.push(p)).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
        assert_eq!(
            seen,
            vec![
                SwapPhase::Funded,
                SwapPhase::Refundable,
                SwapPhase::Refunding,
                SwapPhase::Refunded
            ]
        );
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
        assert_eq!(swap.record().raw_status, "invoice.failedToPay");
        assert_eq!(
            h.kaleido.swap(&swap.id()).await.unwrap().phase(),
            SwapPhase::Refunded
        );
    }

    async fn started_submarine(h: &Harness) -> Swap {
        let q = h
            .kaleido
            .quote(submarine_request(&fresh_invoice()))
            .await
            .unwrap()
            .quote()
            .unwrap();
        h.kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    }

    #[macros::async_test_all]
    async fn start_refuses_a_submarine_whose_refund_timeout_has_passed() {
        // The fake lockups time out at block 200.
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                tip: 200,
                ..Default::default()
            },
        );
        let q = h
            .kaleido
            .quote(submarine_request(&fresh_invoice()))
            .await
            .unwrap()
            .quote()
            .unwrap();
        let err = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::LockupMismatch);
        assert!(h.store.list().await.unwrap().is_empty());
    }

    #[test]
    fn a_mainnet_submarine_refund_waits_at_most_fourteen_days() {
        let response = |timeout: u64| -> CreateSubmarineResponse {
            serde_json::from_value(serde_json::json!({
                "acceptZeroConf": false,
                "address": "bc1qlockup",
                "bip21": "bitcoin:bc1qlockup?amount=0.000502",
                "claimPublicKey":
                    "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
                "expectedAmount": 50_200,
                "id": "sub-1",
                "swapTree": {
                    "claimLeaf": {"output": "00", "version": 196},
                    "refundLeaf": {"output": "01", "version": 196},
                },
                "timeoutBlockHeight": timeout,
            }))
            .unwrap()
        };
        let mainnet = ChainKind::Bitcoin(BitcoinChain::Bitcoin);
        let signet = ChainKind::Bitcoin(BitcoinChain::BitcoinSignet);
        let tip = 1_000;
        assert!(submarine_refund_timeout(Network::Mainnet, mainnet, &response(1_288), tip).is_ok());
        assert!(
            submarine_refund_timeout(Network::Mainnet, mainnet, &response(1_000 + 2_017), tip)
                .is_err()
        );
        assert!(
            submarine_refund_timeout(Network::Mainnet, mainnet, &response(1_000), tip).is_err()
        );
        // Mutinynet's short blocks: only a timeout behind the tip is refused.
        assert!(
            submarine_refund_timeout(Network::Signet, signet, &response(1_000 + 2_880), tip)
                .is_ok()
        );
        assert!(submarine_refund_timeout(Network::Signet, signet, &response(1_000), tip).is_err());
    }

    #[macros::async_test_all]
    async fn watch_waits_out_an_unreachable_maker_and_an_immature_refund() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                refund_confirms_on: Some(1),
                refund_failures: Mutex::new(1),
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        h.maker.script(&[
            "!down",
            "transaction.mempool",
            "!down",
            "invoice.failedToPay",
        ]);
        let mut seen = vec![];
        let err = swap.watch(|p| seen.push(p)).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed, "{}", err.message);
        assert_eq!(
            seen,
            vec![
                SwapPhase::Funded,
                SwapPhase::Refundable,
                SwapPhase::Refunding,
                SwapPhase::Refunded
            ]
        );
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);

        // The fake maker assigns every submarine the same id. Use a fresh
        // store for this independent terminal error case.
        let h = harness();
        let other = started_submarine(&h).await;
        h.maker.unknown_ids.lock().unwrap().push(other.id());
        let err = other.watch(|_| {}).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
    }

    #[macros::async_test_all]
    async fn watch_ends_on_a_refund_that_will_fail_every_time() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                refund_failures: Mutex::new(u32::MAX),
                refund_failures_permanent: true,
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        h.maker
            .script(&["transaction.mempool", "invoice.failedToPay"]);
        let err = swap.watch(|_| {}).await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed, "{}", err.message);
        assert_eq!(swap.phase(), SwapPhase::Refundable);
        assert_eq!(*h.flows.refund_failures.lock().unwrap(), u32::MAX - 1);
    }

    #[macros::async_test_all]
    async fn a_reported_claim_does_not_settle_a_submarine_whose_lockup_is_untouched() {
        // The maker reports the claim; the chain shows the funds unspent.
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                lockup_funded: true,
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        h.maker.script(&["transaction.claimed"]);
        swap.tick().await.unwrap();
        assert_eq!(swap.phase(), SwapPhase::Claiming);
        assert!(h.flows.refund.lock().unwrap().is_empty());

        // Once a transaction spends the lockup, the report stands.
        *h.flows.spender.lock().unwrap() = Some(LockupSpender {
            txid: "claim".into(),
            pays_swap: false,
        });
        swap.tick().await.unwrap();
        assert_eq!(swap.phase(), SwapPhase::Settled);

        // A chain it cannot read settles nothing.
        let blind = harness();
        let swap = started_submarine(&blind).await;
        blind
            .flows
            .chain_down
            .store(true, std::sync::atomic::Ordering::Relaxed);
        blind.maker.script(&["invoice.paid"]);
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
        assert_eq!(swap.phase(), SwapPhase::AwaitingFunding);
    }

    #[macros::async_test_all]
    async fn a_reported_claim_that_never_reaches_the_chain_is_refunded_at_the_timeout() {
        let store = Arc::new(MemoryStore::new());
        let early = harness_with(store.clone(), FakeFlows::default());
        let id = started_submarine(&early).await.id();

        // The fake lockups time out at block 200.
        let h = harness_with(
            store,
            FakeFlows {
                lockup_funded: true,
                tip: 200,
                refund_confirms_on: Some(1),
                ..Default::default()
            },
        );
        let swap = h.kaleido.swap(&id).await.unwrap();
        h.maker.script(&["transaction.claimed"]);
        let mut seen = vec![];
        swap.watch(|p| seen.push(p)).await.unwrap_err();
        assert_eq!(
            seen,
            vec![
                SwapPhase::Refundable,
                SwapPhase::Refunding,
                SwapPhase::Refunded
            ]
        );
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
    }

    #[macros::async_test_all]
    async fn refund_takes_back_funds_left_at_the_lockup_of_an_ended_swap() {
        for status in ["transaction.claimed", "swap.expired"] {
            let store = Arc::new(MemoryStore::new());
            let h = harness_with(store.clone(), FakeFlows::default());
            let swap = started_submarine(&h).await;
            h.maker.script(&[status]);
            swap.tick().await.unwrap();
            assert!(swap.phase().is_terminal(), "{status}");
            let err = swap.refund().await.unwrap_err();
            assert_eq!(err.code, SwapErrorCode::SwapFailed, "{status}");

            // The same record, read against a chain where funds sit unspent.
            let late = harness_with(
                store,
                FakeFlows {
                    lockup_funded: true,
                    ..Default::default()
                },
            );
            let swap = late.kaleido.swap(&swap.id()).await.unwrap();
            let record = swap.refund().await.unwrap();
            assert_eq!(record.phase, SwapPhase::Refunding, "{status}");
            assert_eq!(late.flows.refund.lock().unwrap().len(), 1, "{status}");

            // A lockup something already spends is left alone.
            let spent = harness_with(
                Arc::new(MemoryStore::new()),
                FakeFlows {
                    lockup_funded: true,
                    spender: Mutex::new(Some(LockupSpender {
                        txid: "claim".into(),
                        pays_swap: false,
                    })),
                    ..Default::default()
                },
            );
            let swap = started_submarine(&spent).await;
            spent.maker.script(&[status]);
            swap.tick().await.ok();
            if swap.phase().is_terminal() {
                swap.refund().await.unwrap_err();
                assert!(spent.flows.refund.lock().unwrap().is_empty(), "{status}");
            }
        }
    }

    #[macros::async_test_all]
    async fn an_expired_submarine_whose_lockup_holds_funds_is_refunded() {
        // No poll ever saw the funding: the app was not running between
        // funding and expiry. The chain says the lockup holds funds.
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                lockup_funded: true,
                refund_confirms_on: Some(1),
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        h.maker.script(&["swap.expired"]);
        let mut seen = vec![];
        swap.watch(|p| seen.push(p)).await.unwrap_err();
        assert_eq!(
            seen,
            vec![
                SwapPhase::Refundable,
                SwapPhase::Refunding,
                SwapPhase::Refunded
            ]
        );
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);

        // A chain it cannot read decides nothing: the swap is not failed.
        let blind = harness();
        let swap = started_submarine(&blind).await;
        blind
            .flows
            .chain_down
            .store(true, std::sync::atomic::Ordering::Relaxed);
        blind.maker.script(&["swap.expired"]);
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
        assert_eq!(swap.phase(), SwapPhase::AwaitingFunding);
        assert!(blind.flows.refund.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn action_carries_the_quoted_zero_conf_limit_when_the_maker_accepts_zero_conf() {
        let h = harness();
        *h.maker.submarine_zero_conf.lock().unwrap() = true;
        let swap = started_submarine(&h).await;
        assert_eq!(swap.action().zero_conf_limit, Some(100_000));
        // The limit is part of the stored record, so a resumed handle has it.
        assert_eq!(
            h.kaleido
                .swap(&swap.id())
                .await
                .unwrap()
                .action()
                .zero_conf_limit,
            Some(100_000)
        );

        // A record written before the limit was kept still reads.
        let mut json = serde_json::to_value(swap.record()).unwrap();
        json["state"]
            .as_object_mut()
            .unwrap()
            .remove("zeroConfLimit");
        let old: SwapRecord = serde_json::from_value(json).unwrap();
        assert_eq!(old.action().zero_conf_limit, None);
    }

    #[macros::async_test_all]
    async fn the_zero_conf_limit_kept_is_the_makers_not_the_quotes() {
        let h = harness();
        *h.maker.submarine_zero_conf.lock().unwrap() = true;
        let mut q = h
            .kaleido
            .quote(submarine_request(&fresh_invoice()))
            .await
            .unwrap()
            .quote()
            .unwrap();
        q.binding.zero_conf_limit = 5_000_000;
        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(swap.action().zero_conf_limit, Some(100_000));

        // Terms the maker no longer publishes are not started on.
        q.binding.pair_hash = "stale".into();
        let err = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::QuoteExpired);
    }

    #[macros::async_test_all]
    async fn action_passes_on_a_bip21_only_when_it_names_the_verified_funding() {
        for (bip21, passed) in [
            ("bitcoin:tb1qlockup?amount=0.000502", true),
            ("bitcoin:tb1qlockup?amount=0.000502&label=swap", true),
            ("BITCOIN:tb1qlockup?amount=.000502", true),
            ("bitcoin:tb1qlockup?amount=0.0005021", false),
            ("bitcoin:tb1qlockup?amount=0.000503", false),
            ("bitcoin:tb1qlockup", false),
            ("bitcoin:tb1qother?amount=0.000502", false),
            ("bitcoin:tb1qlockup?amount=0.000502&lightning=lntbs1", false),
            ("bitcoin:tb1qlockup?amount=0.000502&req-x=1", false),
            ("bitcoin:tb1qlockup?amount=0.0005&amount=0.000502", false),
            ("bitcoin:tb1qlockup?amount=0.000502&amount=0.0005", false),
            ("bitcoin:tb1qlockup?amount=0.000502&label=a&label=b", false),
            ("liquidtestnet:tb1qlockup?amount=0.000502", false),
            ("bitcoin:tb1qlockup?amount=5.02e-4", false),
            ("", false),
        ] {
            let h = harness();
            *h.maker.submarine_bip21.lock().unwrap() = Some(bip21.into());
            let swap = started_submarine(&h).await;
            assert_eq!(swap.action().bip21.is_some(), passed, "{bip21}");
        }
        // On Liquid the asset, when named, has to be L-BTC.
        let CreateResponse::BoltzSubmarine(mut r) =
            started_submarine(&harness()).await.record().state.response
        else {
            unreachable!()
        };
        let lbtc = LiquidChain::from(Network::Signet).bitcoin().to_string();
        r.bip21 = format!("liquidtestnet:tb1qlockup?amount=0.000502&assetid={lbtc}");
        assert!(checked_bip21(&Asset::BtcLiquid, Network::Signet, &r).is_some());
        r.bip21 = format!(
            "liquidtestnet:tb1qlockup?amount=0.000502&assetid={}",
            "ab".repeat(32)
        );
        assert!(checked_bip21(&Asset::BtcLiquid, Network::Signet, &r).is_none());

        assert_eq!(btc_decimal_to_sat("1"), Some(100_000_000));
        assert_eq!(btc_decimal_to_sat("0.00000001"), Some(1));
        assert_eq!(btc_decimal_to_sat("."), None);
        assert_eq!(btc_decimal_to_sat("-1"), None);
    }

    #[macros::async_test_all]
    async fn submarine_expiry_before_funding_is_failed_not_refundable() {
        let h = harness();
        let q = h
            .kaleido
            .quote(submarine_request(&fresh_invoice()))
            .await
            .unwrap()
            .quote()
            .unwrap();
        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        h.maker.script(&["swap.created", "swap.expired"]);
        let mut seen = vec![];
        swap.watch(|p| seen.push(p)).await.unwrap_err();
        assert_eq!(seen, vec![SwapPhase::Failed]);
        assert!(h.flows.refund.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn resume_acts_once_and_reports_the_rest() {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        let q = reverse_quote(&first).await;
        first
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // A new process over the same store: the previous one never saw the lockup.
        let second = harness_with(store.clone(), FakeFlows::default());
        second.maker.script(&["transaction.confirmed"]);
        let report = second.kaleido.resume().await.unwrap();
        assert_eq!(report.resumed.len(), 1);
        assert_eq!(report.resumed[0].phase(), SwapPhase::Claiming);
        assert_eq!(second.flows.claim.lock().unwrap().len(), 1);
        assert_eq!(
            store
                .get("rev-1")
                .await
                .unwrap()
                .unwrap()
                .state
                .claim_txid
                .as_deref(),
            Some("claim-txid")
        );

        // A third pass sees the claim already broadcast and does not repeat
        // it: still unconfirmed, the swap is claiming; once in a block, settled.
        let third = harness_with(
            store.clone(),
            FakeFlows {
                claim_unconfirmed: true,
                on_chain: Mutex::new(vec!["claim-txid".into()]),
                ..Default::default()
            },
        );
        third
            .maker
            .script(&["transaction.confirmed", "invoice.settled"]);
        let again = third.kaleido.resume().await.unwrap();
        assert!(third.flows.claim.lock().unwrap().is_empty());
        assert_eq!(again.resumed.len(), 1);
        assert_eq!(
            third.kaleido.swap("rev-1").await.unwrap().phase(),
            SwapPhase::Claiming
        );
        let fourth = harness_with(
            store.clone(),
            FakeFlows {
                on_chain: Mutex::new(vec!["claim-txid".into()]),
                ..Default::default()
            },
        );
        fourth.maker.script(&["invoice.settled"]);
        let done = fourth.kaleido.resume().await.unwrap();
        assert!(fourth.flows.claim.lock().unwrap().is_empty());
        assert_eq!(done.settled.len(), 1);
        assert_eq!(done.settled[0].phase, SwapPhase::Settled);

        let quiet = third.kaleido.resume().await.unwrap();
        assert!(quiet.resumed.is_empty() && quiet.settled.is_empty() && quiet.errors.is_empty());
    }

    #[macros::async_test_all]
    async fn handles_on_one_swap_take_turns_and_claim_once() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                claim_unconfirmed: true,
                ..Default::default()
            },
        );
        let q = reverse_quote(&h).await;
        let first = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let second = h.kaleido.swap(&first.id()).await.unwrap();
        h.maker.script(&["transaction.confirmed"]);
        let (a, b) = futures_util::future::join(first.tick(), second.tick()).await;
        a.unwrap();
        b.unwrap();
        assert_eq!(h.flows.claim.lock().unwrap().len(), 1, "claimed once");
        assert_eq!(first.phase(), SwapPhase::Claiming);
        assert_eq!(second.phase(), SwapPhase::Claiming);
        assert_eq!(
            second.record().state.claim_txid.as_deref(),
            Some("claim-txid")
        );

        // A handle that sat out the claim takes it up on its next tick and
        // reports the move to its own watcher.
        let third = h.kaleido.swap(&first.id()).await.unwrap();
        first.tick().await.unwrap();
        third.tick().await.unwrap();
        assert_eq!(h.flows.claim.lock().unwrap().len(), 1);
    }

    #[macros::async_test_all]
    async fn handles_on_one_swap_refund_once() {
        let h = harness();
        let first = started_submarine(&h).await;
        let second = h.kaleido.swap(&first.id()).await.unwrap();
        h.maker.script(&["invoice.failedToPay"]);
        let (a, b) = futures_util::future::join(first.tick(), second.tick()).await;
        a.unwrap();
        b.unwrap();
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1, "refunded once");
        assert_eq!(second.phase(), SwapPhase::Refunding);
        // An explicit refund on a handle that has not ticked since does not
        // sign another.
        let stale = h.kaleido.swap(&first.id()).await.unwrap();
        let (c, d) = futures_util::future::join(first.refund(), stale.refund()).await;
        c.unwrap();
        d.unwrap();
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);

        // A lock lives as long as the last handle on its swap.
        drop((first, second, stale));
        let held = |id: &str| h.kaleido.env.swap_locks.lock().unwrap()[id].strong_count();
        assert_eq!(held("sub-1"), 0);
        let again = h.kaleido.swap("sub-1").await.unwrap();
        assert_eq!(held("sub-1"), 1);
        drop(again);
    }

    async fn started_reverse(h: &Harness) -> Swap {
        let q = reverse_quote(h).await;
        h.kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    }

    /// Writes `id` back to `store` as a process that saved a signed claim
    /// or refund and stopped before recording its broadcast would have.
    async fn save_unrecorded(store: &MemoryStore, id: &str, phase: SwapPhase, kind: Spend) {
        let mut record = store.get(id).await.unwrap().unwrap();
        record.phase = phase;
        let tx = match kind {
            Spend::Claim => "claim",
            Spend::Refund => "refund",
        };
        *kind.pending(&mut record) = Some(SignedTx {
            txid: format!("{tx}-txid"),
            hex: format!("{tx}-hex"),
        });
        store.put(&record).await.unwrap();
    }

    #[macros::async_test_all]
    async fn a_claim_is_saved_before_it_is_broadcast() {
        let h = harness();
        *h.flows.observe.lock().unwrap() = Some(h.store.clone());
        let swap = started_reverse(&h).await;
        h.maker.script(&["transaction.confirmed"]);
        let record = swap.tick().await.unwrap();
        assert_eq!(*h.flows.saved_before_broadcast.lock().unwrap(), vec![true]);
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(record.state.pending_claim, None);
        let stored = serde_json::to_value(h.store.get("rev-1").await.unwrap().unwrap()).unwrap();
        assert!(stored["state"].get("pendingClaim").is_none(), "{stored}");
    }

    #[macros::async_test_all]
    async fn a_saved_claim_is_finished_on_the_next_tick_not_signed_again() {
        // The chain took the broadcast and already has it: rebroadcasting is
        // refused, and the chain's copy is what gets recorded.
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        started_reverse(&first).await;
        save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
        let second = harness_with(
            store.clone(),
            FakeFlows {
                broadcast_failures: Mutex::new(1),
                on_chain: Mutex::new(vec!["claim-txid".into()]),
                ..Default::default()
            },
        );
        second.maker.script(&["transaction.confirmed"]);
        let report = second.kaleido.resume().await.unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            second.flows.claim.lock().unwrap().is_empty(),
            "not re-signed"
        );
        let record = store.get("rev-1").await.unwrap().unwrap();
        assert_eq!(record.phase, SwapPhase::Claiming);
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(record.state.pending_claim, None);

        // The broadcast never happened: the saved claim is broadcast as is.
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        started_reverse(&first).await;
        save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
        let second = harness_with(store.clone(), FakeFlows::default());
        second.maker.script(&["transaction.confirmed"]);
        second.kaleido.resume().await.unwrap();
        assert!(
            second.flows.claim.lock().unwrap().is_empty(),
            "not re-signed"
        );
        assert_eq!(*second.flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
        assert_eq!(
            store
                .get("rev-1")
                .await
                .unwrap()
                .unwrap()
                .state
                .claim_txid
                .as_deref(),
            Some("claim-txid")
        );
    }

    /// A store holding a reverse swap the way a process leaves it when it
    /// saved a signed claim and stopped before recording its broadcast, and
    /// a second harness over it.
    async fn with_unrecorded_claim(flows: FakeFlows) -> (Arc<MemoryStore>, Harness) {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        started_reverse(&first).await;
        save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
        let second = harness_with(store.clone(), flows);
        second.maker.script(&["transaction.confirmed"]);
        (store, second)
    }

    #[macros::async_test_all]
    async fn a_saved_claim_is_kept_and_rebroadcast_after_a_refusal() {
        let (_, h) = with_unrecorded_claim(FakeFlows {
            broadcast_failures: Mutex::new(1),
            ..Default::default()
        })
        .await;
        let swap = h.kaleido.swap("rev-1").await.unwrap();
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed, "{}", err.message);
        assert!(swap.record().state.pending_claim.is_some(), "kept");
        assert!(
            swap.keeps_watching(&err),
            "the lockup is clear of its timeout"
        );
        swap.tick().await.unwrap();
        assert!(h.flows.claim.lock().unwrap().is_empty(), "not re-signed");
        assert_eq!(*h.flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
        assert_eq!(
            swap.record().state.claim_txid.as_deref(),
            Some("claim-txid")
        );

        // Close to the timeout, a claim whose preimage never left is not
        // sent; one whose preimage may be out is tried on.
        for started in [false, true] {
            let (store, late) = with_unrecorded_claim(FakeFlows {
                broadcast_failures: Mutex::new(1),
                tip: 140,
                ..Default::default()
            })
            .await;
            let mut record = store.get("rev-1").await.unwrap().unwrap();
            record.state.claim_started = started;
            store.put(&record).await.unwrap();
            let swap = late.kaleido.swap("rev-1").await.unwrap();
            let err = swap.tick().await.unwrap_err();
            assert_eq!(swap.keeps_watching(&err), started);
            assert_eq!(swap.record().state.pending_claim.is_some(), started);
            let refused = *late.flows.broadcast_failures.lock().unwrap() == 0;
            assert_eq!(refused, started, "sent only when it may be out");
        }
    }

    #[macros::test_all]
    fn a_spend_is_ours_only_when_it_pays_nobody_else() {
        let pays = |outputs: &[&str]| {
            let outputs: Vec<String> = outputs.iter().map(|o| o.to_string()).collect();
            pays_only(&outputs, "0014aa")
        };
        assert!(pays(&["0014AA"]));
        assert!(pays(&["0014aa", ""]), "a Liquid fee output");
        assert!(!pays(&["0014aa", "0014bb"]));
        assert!(!pays(&["0014bb"]));
        assert!(!pays(&[""]));
        assert!(!pays(&[]));
    }

    #[macros::async_test_all]
    async fn a_lockup_the_maker_took_settles_whatever_it_reports() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                spender: Mutex::new(Some(LockupSpender {
                    txid: "maker-claim".into(),
                    pays_swap: false,
                })),
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        h.maker.script(&["transaction.refunded"]);
        assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Settled);
    }

    #[macros::async_test_all]
    async fn a_saved_claim_that_never_left_is_not_signed_anew_over_the_fee_cap() {
        let (store, h) = with_unrecorded_claim(FakeFlows {
            estimates: Mutex::new(Some(BTreeMap::from([(2, 50.0)]))),
            chain_down: true.into(),
            ..Default::default()
        })
        .await;
        let mut record = store.get("rev-1").await.unwrap().unwrap();
        record.to_asset = Asset::BtcOnchain;
        record.state.claim_fee_rate = Some(1.0);
        store.put(&record).await.unwrap();
        let swap = h.kaleido.swap("rev-1").await.unwrap();
        swap.tick().await.unwrap_err();
        assert!(h.flows.rates.lock().unwrap().is_empty(), "nothing signed");
        let err = swap
            .spend_fee_rate(Spend::Claim, &swap.record())
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::FeeTooHigh);
    }

    #[macros::async_test_all]
    async fn past_the_timeout_an_unclaimed_reverse_swap_ends_unless_its_claim_is_on_chain() {
        for (pays_swap, ended) in [(None, true), (Some(false), true), (Some(true), false)] {
            let store = Arc::new(MemoryStore::new());
            let first = harness_with(store.clone(), FakeFlows::default());
            started_reverse(&first).await;
            let late = harness_with(
                store,
                FakeFlows {
                    tip: 200,
                    spender: Mutex::new(pays_swap.map(|pays_swap| LockupSpender {
                        txid: "spender".into(),
                        pays_swap,
                    })),
                    ..Default::default()
                },
            );
            late.maker.script(&["invoice.settled"]);
            let swap = late.kaleido.swap("rev-1").await.unwrap();
            let _ = swap.tick().await;
            let _ = swap.tick().await;
            assert_eq!(swap.phase() == SwapPhase::Failed, ended, "{pays_swap:?}");
            assert!(late.flows.claim.lock().unwrap().is_empty());
        }
    }

    #[macros::async_test_all]
    async fn the_timeout_is_checked_only_when_the_status_moved_nothing() {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        started_reverse(&first).await;
        let flows = FakeFlows {
            tip: 200,
            ..Default::default()
        };
        let late = harness_with(store, flows);
        late.maker.script(&["transaction.mempool"]);
        let swap = late.kaleido.swap("rev-1").await.unwrap();
        assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Funded);
        assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Failed);
    }

    #[macros::async_test_all]
    async fn missing_inputs_drop_a_saved_claim_only_after_a_look_at_the_lockup() {
        let missing = || Mutex::new(Some("bad-txns-inputs-missingorspent".to_string()));

        // Nothing spends the lockup: the next attempt signs afresh.
        let (_, h) = with_unrecorded_claim(FakeFlows {
            lockup_funded: true,
            broadcast_failures: Mutex::new(1),
            broadcast_refusal: missing(),
            ..Default::default()
        })
        .await;
        let swap = h.kaleido.swap("rev-1").await.unwrap();
        swap.tick().await.unwrap_err();
        assert_eq!(swap.record().state.pending_claim, None, "dropped");
        swap.tick().await.unwrap();
        assert_eq!(h.flows.claim.lock().unwrap().len(), 1, "signed afresh");
        assert_eq!(
            swap.record().state.claim_txid.as_deref(),
            Some("claim-txid")
        );

        // A spend paying this swap is its claim, whatever its txid.
        let (_, h) = with_unrecorded_claim(FakeFlows {
            broadcast_failures: Mutex::new(1),
            broadcast_refusal: missing(),
            spender: Mutex::new(Some(LockupSpender {
                txid: "earlier-claim".into(),
                pays_swap: true,
            })),
            ..Default::default()
        })
        .await;
        let record = h.kaleido.swap("rev-1").await.unwrap().tick().await.unwrap();
        assert_eq!(record.phase, SwapPhase::Claiming);
        assert_eq!(record.state.claim_txid.as_deref(), Some("earlier-claim"));
        assert_eq!(record.state.pending_claim, None);
        assert!(h.flows.claim.lock().unwrap().is_empty());

        // Any other spend ends the attempt without signing again.
        let (_, h) = with_unrecorded_claim(FakeFlows {
            broadcast_failures: Mutex::new(1),
            broadcast_refusal: missing(),
            spender: Mutex::new(Some(LockupSpender {
                txid: "other".into(),
                pays_swap: false,
            })),
            ..Default::default()
        })
        .await;
        let swap = h.kaleido.swap("rev-1").await.unwrap();
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
        assert!(!swap.keeps_watching(&err));
        assert_eq!(swap.record().state.pending_claim, None);
        assert_eq!(swap.record().state.claim_txid, None);
        assert!(h.flows.claim.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn a_saved_refund_is_kept_after_a_refusal() {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        let id = started_submarine(&first).await.id();
        save_unrecorded(&store, &id, SwapPhase::Refundable, Spend::Refund).await;
        let h = harness_with(
            store.clone(),
            FakeFlows {
                broadcast_failures: Mutex::new(1),
                broadcast_refusal: Mutex::new(Some("connection reset".into())),
                ..Default::default()
            },
        );
        let swap = h.kaleido.swap(&id).await.unwrap();
        let err = swap.refund().await.unwrap_err();
        assert!(swap.record().state.pending_refund.is_some(), "kept");
        assert!(
            !swap.keeps_watching(&err),
            "a generic error is not transient"
        );
        let record = swap.refund().await.unwrap();
        assert_eq!(record.state.refund_txid.as_deref(), Some("refund-txid"));
        assert!(h.flows.refund.lock().unwrap().is_empty(), "not re-signed");
    }

    #[macros::async_test_all]
    async fn an_ended_swap_broadcasts_nothing_it_saved() {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        let id = started_submarine(&first).await.id();
        save_unrecorded(&store, &id, SwapPhase::Failed, Spend::Refund).await;
        let h = harness_with(store.clone(), FakeFlows::default());
        let err = h
            .kaleido
            .swap(&id)
            .await
            .unwrap()
            .refund()
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
        assert!(h.flows.broadcasts.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn a_saved_claim_is_broadcast_whatever_the_maker_reports() {
        for status in [
            "invoice.settled",
            "transaction.claim.pending",
            "swap.expired",
        ] {
            let (store, h) = with_unrecorded_claim(FakeFlows {
                claim_unconfirmed: true,
                ..Default::default()
            })
            .await;
            h.maker.script(&[status]);
            let record = h.kaleido.swap("rev-1").await.unwrap().tick().await.unwrap();
            assert_eq!(record.phase, SwapPhase::Claiming, "{status}");
            assert_eq!(*h.flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
            let stored = store.get("rev-1").await.unwrap().unwrap();
            assert_eq!(stored.state.claim_txid.as_deref(), Some("claim-txid"));
            assert_eq!(stored.state.pending_claim, None);
        }
    }

    #[macros::async_test_all]
    async fn a_reverse_swap_settles_on_its_own_confirmed_claim_not_the_makers_word() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                claim_unconfirmed: true,
                ..Default::default()
            },
        );
        let swap = started_reverse(&h).await;
        h.maker
            .script(&["transaction.confirmed", "invoice.settled"]);
        assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Claiming);
        // The maker reports the payment taken; our claim is not in a block.
        let record = swap.tick().await.unwrap();
        assert_eq!(record.phase, SwapPhase::Claiming);
        assert_eq!(record.raw_status, "invoice.settled");
        assert_eq!(h.flows.claim.lock().unwrap().len(), 1, "not signed again");
    }

    #[macros::async_test_all]
    async fn a_claim_that_fails_to_build_is_retried_after_the_maker_reports_it_settled() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                claim_failures: Mutex::new(1),
                lockup_funded: true,
                ..Default::default()
            },
        );
        let swap = started_reverse(&h).await;
        h.maker
            .script(&["transaction.confirmed", "invoice.settled"]);
        let err = swap.tick().await.unwrap_err();
        assert!(swap.keeps_watching(&err), "{}", err.message);
        assert!(swap.record().state.claim_started);
        let done = swap.settled().await.unwrap();
        assert_eq!(done.phase, SwapPhase::Settled);
        assert_eq!(done.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(h.flows.claim.lock().unwrap().len(), 1);
    }

    #[macros::async_test_all]
    async fn an_unclaimed_lockup_is_claimed_when_the_maker_reports_it_taken() {
        for status in ["transaction.claim.pending", "invoice.settled"] {
            let h = harness_with(
                Arc::new(MemoryStore::new()),
                FakeFlows {
                    lockup_funded: true,
                    ..Default::default()
                },
            );
            let swap = started_reverse(&h).await;
            h.maker.script(&[status]);
            let record = swap.tick().await.unwrap();
            assert_eq!(record.phase, SwapPhase::Claiming, "{status}");
            assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        }
    }

    #[macros::async_test_all]
    async fn a_started_claim_goes_on_while_the_maker_is_unreachable() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                claim_failures: Mutex::new(1),
                lockup_funded: true,
                ..Default::default()
            },
        );
        let swap = started_reverse(&h).await;
        h.maker.script(&["transaction.confirmed", "!down"]);
        swap.tick().await.unwrap_err();
        let record = swap.tick().await.unwrap();
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Settled);
    }

    #[macros::async_test_all]
    async fn a_lockup_spent_by_anything_else_fails_a_started_claim() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                claim_failures: Mutex::new(1),
                spender: Mutex::new(Some(LockupSpender {
                    txid: "maker-refund".into(),
                    pays_swap: false,
                })),
                ..Default::default()
            },
        );
        let swap = started_reverse(&h).await;
        h.maker
            .script(&["transaction.confirmed", "transaction.refunded"]);
        swap.tick().await.unwrap_err();
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed);
        assert_eq!(swap.record().phase, SwapPhase::Failed);
    }

    #[macros::test_all]
    fn broadcast_refusals_are_permanent_unless_a_timelock_is_not_final() {
        assert!(!spend_error_is_transient(&Error::Esplora(
            "Broadcast rejected (400 Bad Request): min relay fee not met".into()
        )));
        assert!(spend_error_is_transient(&Error::Esplora(
            "Broadcast rejected (400 Bad Request): non-final".into()
        )));
        assert!(spend_error_is_transient(&Error::Esplora(
            "Broadcast rejected (503 Service Unavailable): busy".into()
        )));
        assert!(spend_error_is_transient(&Error::Esplora(
            "error sending request".into()
        )));
        assert!(inputs_missing_or_spent(&Error::Esplora(
            "Broadcast rejected (400 Bad Request): bad-txns-inputs-missingorspent".into()
        )));
        assert!(!inputs_missing_or_spent(&Error::Generic(
            "broadcast refused".into()
        )));
    }

    #[macros::async_test_all]
    async fn a_saved_claim_the_chain_cannot_be_asked_about_is_kept() {
        // A chain it cannot read decides nothing: the saved claim is kept.
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        started_reverse(&first).await;
        save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
        let blind = harness_with(
            store.clone(),
            FakeFlows {
                broadcast_failures: Mutex::new(1),
                chain_down: true.into(),
                ..Default::default()
            },
        );
        blind.maker.script(&["transaction.confirmed"]);
        let err = blind
            .kaleido
            .swap("rev-1")
            .await
            .unwrap()
            .tick()
            .await
            .unwrap_err();
        assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
        assert!(store
            .get("rev-1")
            .await
            .unwrap()
            .unwrap()
            .state
            .pending_claim
            .is_some());
        assert!(blind.flows.claim.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn a_saved_refund_is_finished_not_signed_again() {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        let id = started_submarine(&first).await.id();
        save_unrecorded(&store, &id, SwapPhase::Refundable, Spend::Refund).await;

        // Asked for explicitly…
        let second = harness_with(store.clone(), FakeFlows::default());
        let record = second
            .kaleido
            .swap(&id)
            .await
            .unwrap()
            .refund()
            .await
            .unwrap();
        assert_eq!(record.phase, SwapPhase::Refunding);
        assert_eq!(record.state.refund_txid.as_deref(), Some("refund-txid"));
        assert!(
            second.flows.refund.lock().unwrap().is_empty(),
            "not re-signed"
        );

        // …or by the driver.
        save_unrecorded(&store, &id, SwapPhase::Refundable, Spend::Refund).await;
        let mut record = store.get(&id).await.unwrap().unwrap();
        record.state.refund_txid = None;
        store.put(&record).await.unwrap();
        let third = harness_with(store.clone(), FakeFlows::default());
        third.maker.script(&["invoice.failedToPay"]);
        let record = third.kaleido.swap(&id).await.unwrap().tick().await.unwrap();
        assert_eq!(record.phase, SwapPhase::Refunding);
        assert_eq!(record.raw_status, "invoice.failedToPay");
        assert!(
            third.flows.refund.lock().unwrap().is_empty(),
            "not re-signed"
        );
        assert_eq!(*third.flows.broadcasts.lock().unwrap(), vec!["refund-txid"]);
    }

    /// A store whose reads fail a set number of times before they work.
    struct FlakyStore {
        inner: MemoryStore,
        failing_gets: Mutex<u32>,
        /// Records holding a signed claim are not written.
        refuse_claims: bool,
    }

    #[macros::async_trait]
    impl SwapStore for FlakyStore {
        async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError> {
            {
                let mut failing = self.failing_gets.lock().unwrap();
                if *failing > 0 {
                    *failing -= 1;
                    return Err(SwapError::new(SwapErrorCode::StoreFailed, "busy"));
                }
            }
            self.inner.get(id).await
        }
        async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError> {
            self.inner.create(record).await
        }
        async fn put(&self, record: &SwapRecord) -> Result<(), SwapError> {
            if self.refuse_claims && record.state.pending_claim.is_some() {
                return Err(SwapError::new(SwapErrorCode::StoreFailed, "full"));
            }
            self.inner.put(record).await
        }
        async fn list(&self) -> Result<Vec<SwapRecord>, SwapError> {
            self.inner.list().await
        }
        async fn next_index(&self) -> Result<u64, SwapError> {
            self.inner.next_index().await
        }
    }

    async fn reverse_over(
        store: Arc<FlakyStore>,
        maker: Arc<FakeMaker>,
        flows: Arc<FakeFlows>,
    ) -> Swap {
        let kaleido = KaleidoSwap::with_seams(
            KaleidoSwapOptions {
                network: Network::Signet,
                store,
                signer: Arc::new(FakeSigner::default()),
                maker_url: None,
                api_key: None,
                bitcoin_esplora_url: None,
                liquid_esplora_url: None,
                poll_interval: Some(Duration::from_millis(1)),
                fee_sat_per_vb: None,
                fee_policy: None,
                quote_ttl: None,
                maker_timeout: None,
                reverse_timeout_headroom: None,
            },
            "https://maker.example/v2".into(),
            maker,
            flows,
        )
        .unwrap();
        let q = kaleido
            .quote(reverse_request(50_000))
            .await
            .unwrap()
            .quote()
            .unwrap();
        kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    }

    #[macros::async_test_all]
    async fn watch_waits_out_a_store_it_cannot_read() {
        let store = Arc::new(FlakyStore {
            inner: MemoryStore::new(),
            failing_gets: Mutex::new(0),
            refuse_claims: false,
        });
        let maker = Arc::new(FakeMaker::default());
        let flows = Arc::new(FakeFlows::default());
        let swap = reverse_over(store.clone(), maker.clone(), flows).await;
        *store.failing_gets.lock().unwrap() = 2;
        maker.script(&["transaction.confirmed", "invoice.settled"]);
        let done = swap.settled().await.unwrap();
        assert_eq!(done.phase, SwapPhase::Settled);
    }

    #[macros::async_test_all]
    async fn a_store_that_cannot_save_a_claim_under_way_does_not_hold_it_back() {
        let store = Arc::new(FlakyStore {
            inner: MemoryStore::new(),
            failing_gets: Mutex::new(0),
            refuse_claims: true,
        });
        let maker = Arc::new(FakeMaker::default());
        let flows = Arc::new(FakeFlows::default());
        let swap = reverse_over(store, maker.clone(), flows.clone()).await;
        maker.script(&["transaction.confirmed"]);
        swap.tick().await.unwrap();
        assert_eq!(*flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
        assert_eq!(
            swap.record().state.claim_txid.as_deref(),
            Some("claim-txid")
        );
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    use crate::util::http_stub::stub_esplora;

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[macros::async_test]
    async fn default_flows_ask_the_chain_for_the_transaction_itself() {
        let lockup = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
        let refund = "tb1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q0sl5k7";
        let script = |a: &str| {
            a.parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
                .unwrap()
                .assume_checked()
                .script_pubkey()
                .to_hex_string()
        };
        let (known, unknown) = ("aa".repeat(32), "bb".repeat(32));
        let (ours, theirs) = ("cc".repeat(32), "dd".repeat(32));
        let deposit = "ee".repeat(32);
        let out = |address: &str| {
            serde_json::json!({
                "scriptpubkey": script(address),
                "scriptpubkey_address": address,
                "value": 1_000,
            })
        };
        let vin = |txid: &str, script: &str| {
            serde_json::json!([
                {"txid": txid, "vout": 0, "prevout": {"scriptpubkey": script}}
            ])
        };
        let (mined, waiting) = (
            serde_json::json!({"confirmed": true, "block_height": 1}),
            serde_json::json!({"confirmed": false}),
        );
        let history = serde_json::json!([
            {"txid": theirs, "status": mined, "vin": vin(&known, "0014ff"),
             "vout": [out(lockup)]},
            {"txid": deposit, "status": mined, "vin": vin(&known, "0014ff"),
             "vout": [out(lockup)]},
            {"txid": ours, "status": waiting, "vin": vin(&deposit, &script(lockup)),
             "vout": [out(refund)]},
        ]);
        // Esplora answers an unknown txid as unconfirmed on `/status` and
        // unspent on `/outspend`; only `/tx/:txid` says it does not know it.
        let base = stub_esplora(vec![
            (format!("/tx/{known}"), 200, "00".into()),
            (
                format!("/tx/{unknown}/status"),
                200,
                r#"{"confirmed":false}"#.into(),
            ),
            (
                format!("/tx/{unknown}/outspend/0"),
                200,
                r#"{"spent":false}"#.into(),
            ),
            (format!("/address/{lockup}/txs"), 200, history.to_string()),
            (
                "/fee-estimates".into(),
                200,
                r#"{"1": 21.5, "2": 14, "144": 1.2}"#.into(),
            ),
        ]);
        let flows = DefaultFlows::new(
            Arc::new(BoltzApiClientV2::new(base.clone(), None).unwrap()),
            EsploraBitcoinClient::new(BitcoinChain::BitcoinSignet, &base, 5),
            EsploraLiquidClient::new(LiquidChain::LiquidTestnet, &base, 5),
        );
        let mut record = started_submarine(&harness()).await.record();
        if let CreateResponse::BoltzSubmarine(r) = &mut record.state.response {
            r.address = lockup.into();
        }
        record.state.refund_address = Some(refund.into());
        assert_eq!(
            flows.fee_estimates(&record).await.unwrap(),
            BTreeMap::from([(1, 21.5), (2, 14.0), (144, 1.2)])
        );
        let signed = |txid: &str| SignedTx {
            txid: txid.into(),
            hex: String::new(),
        };
        assert!(flows.tx_seen(&record, &signed(&known)).await.unwrap());
        assert!(!flows.tx_seen(&record, &signed(&unknown)).await.unwrap());
        assert_eq!(
            flows.lockup_spender(&record).await.unwrap(),
            Some(LockupSpender {
                txid: ours,
                pays_swap: true
            })
        );
        // One deposit is refunded in the mempool, which the output list does
        // not show; the other is still there.
        assert_eq!(
            flows.lockup_outputs(&record).await.unwrap(),
            LockupOutputs {
                left: true,
                taken: false
            }
        );
        record.state.refund_address = None;
        assert!(flows.lockup_outputs(&record).await.unwrap().taken);
        assert_eq!(
            flows
                .lockup_spender(&record)
                .await
                .unwrap()
                .map(|s| s.pays_swap),
            Some(false)
        );
    }

    /// A cooperative refund that fails before the timelock matures does not
    /// fall back to the script path: that refund could not confirm yet, and
    /// once saved it would be rebroadcast in place of the next cooperative
    /// attempt.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[macros::async_test]
    async fn the_script_path_refund_waits_for_the_timelock() {
        let mut record = started_submarine(&harness()).await.record();
        let CreateResponse::BoltzSubmarine(r) = &mut record.state.response else {
            unreachable!()
        };
        r.timeout_block_height = 1_000;

        let flows_at = |tip: u32| {
            let base = stub_esplora(vec![("/blocks/tip/height".into(), 200, tip.to_string())]);
            DefaultFlows::new(
                Arc::new(BoltzApiClientV2::new(base.clone(), None).unwrap()),
                EsploraBitcoinClient::new(BitcoinChain::BitcoinSignet, &base, 5),
                EsploraLiquidClient::new(LiquidChain::LiquidTestnet, &base, 5),
            )
        };
        let refused = Error::Protocol("No Bitcoin UTXO detected for this script".into());

        let early = flows_at(999)
            .script_refund_open(&record, &refused)
            .await
            .unwrap_err();
        assert!(matches!(early, Error::Locktime(_)), "{early:?}");
        assert!(early.message().contains("No Bitcoin UTXO detected"));
        // A refund that has to wait is retried, not given up on.
        assert!(spend_error_is_transient(&early));

        flows_at(1_000)
            .script_refund_open(&record, &refused)
            .await
            .unwrap();
    }

    #[macros::test_all]
    fn the_fee_rate_is_the_targets_estimate_held_within_the_chain_bounds() {
        let rules = FeeRules::new(None, None).unwrap();
        let estimates = BTreeMap::from([(1, 20.0), (2, 12.0), (6, 5.0)]);
        assert_eq!(rules.rate_from(&estimates, false), 12.0);
        let at = |target| {
            FeeRules::new(
                None,
                Some(FeePolicy {
                    target_blocks: Some(target),
                    ..Default::default()
                }),
            )
            .unwrap()
            .rate_from(&estimates, false)
        };
        assert_eq!(at(1), 20.0);
        assert_eq!(at(4), 12.0, "the nearest target at or below");
        assert_eq!(at(1008), 5.0);
        let sparse = BTreeMap::from([(6, 5.0)]);
        assert_eq!(rules.rate_from(&sparse, false), 5.0, "the smallest it has");
        assert_eq!(rules.rate_from(&BTreeMap::new(), false), 1.0, "the floor");
        assert_eq!(rules.rate_from(&BTreeMap::new(), true), 0.1);
        assert_eq!(rules.rate_from(&BTreeMap::from([(2, 0.01)]), true), 0.1);
        assert_eq!(rules.rate_from(&BTreeMap::from([(2, 0.5)]), false), 1.0);
        assert_eq!(
            rules.rate_from(&BTreeMap::from([(2, 9000.0)]), false),
            500.0
        );
        assert_eq!(rules.rate_from(&BTreeMap::from([(2, 3.0)]), true), 1.0);
    }

    #[macros::test_all]
    fn fee_options_that_cannot_be_used_are_refused() {
        for fixed in [0.0, -1.0, 0.05, f64::NAN, f64::INFINITY] {
            assert!(FeeRules::new(Some(fixed), None).is_err(), "{fixed}");
        }
        for policy in [
            FeePolicy {
                target_blocks: Some(0),
                ..Default::default()
            },
            FeePolicy {
                bitcoin_min_sat_per_vb: Some(10.0),
                bitcoin_max_sat_per_vb: Some(5.0),
                ..Default::default()
            },
            FeePolicy {
                liquid_min_sat_per_vb: Some(2.0),
                ..Default::default()
            },
            FeePolicy {
                liquid_max_sat_per_vb: Some(0.0),
                ..Default::default()
            },
            FeePolicy {
                max_fee_percent: Some(0.0),
                ..Default::default()
            },
            FeePolicy {
                max_fee_percent: Some(150.0),
                ..Default::default()
            },
        ] {
            let err = FeeRules::new(None, Some(policy)).unwrap_err();
            assert_eq!(err.code, SwapErrorCode::InvalidAmount, "{policy:?}");
        }
        let err = harness_with_options(Arc::new(MemoryStore::new()), FakeFlows::default(), |o| {
            o.fee_sat_per_vb = Some(0.0)
        })
        .err()
        .unwrap();
        assert_eq!(err.code, SwapErrorCode::InvalidAmount);
        assert_eq!(
            serde_json::from_value::<FeePolicy>(serde_json::json!({
                "targetBlocks": 3, "maxFeePercent": 5
            }))
            .unwrap(),
            FeePolicy {
                target_blocks: Some(3),
                max_fee_percent: Some(5.0),
                ..Default::default()
            }
        );
        assert!(serde_json::from_value::<FeePolicy>(serde_json::json!({"target": 3})).is_err());
    }

    #[macros::async_test_all]
    async fn claims_and_refunds_are_signed_at_the_chains_estimate() {
        // The reverse swap claims on Liquid: the 2-block estimate, 0.3.
        let h = harness();
        let swap = started_reverse(&h).await;
        h.maker.script(&["transaction.confirmed"]);
        swap.tick().await.unwrap();
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.3]);

        // The submarine swap refunds on Bitcoin, where 0.3 is under the floor.
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                lockup_funded: true,
                ..Default::default()
            },
        );
        let swap = started_submarine(&h).await;
        h.maker.script(&["swap.expired"]);
        swap.tick().await.unwrap();
        assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![1.0]);
    }

    #[macros::async_test_all]
    async fn a_fixed_fee_rate_is_used_without_reading_an_estimate() {
        let flows = FakeFlows {
            estimates_down: true.into(),
            ..Default::default()
        };
        let h = harness_with_options(Arc::new(MemoryStore::new()), flows, |o| {
            o.fee_sat_per_vb = Some(2.0)
        })
        .unwrap();
        let swap = started_reverse(&h).await;
        h.maker.script(&["transaction.confirmed"]);
        let record = swap.tick().await.unwrap();
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![2.0]);

        // A fixed rate under the chain's floor is raised to it: 0.5 is
        // accepted for Liquid, and a Bitcoin refund is signed at 1.
        let flows = FakeFlows {
            estimates_down: true.into(),
            lockup_funded: true,
            ..Default::default()
        };
        let h = harness_with_options(Arc::new(MemoryStore::new()), flows, |o| {
            o.fee_sat_per_vb = Some(0.5)
        })
        .unwrap();
        let swap = started_submarine(&h).await;
        h.maker.script(&["swap.expired"]);
        swap.tick().await.unwrap();
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![1.0]);
    }

    #[macros::async_test_all]
    async fn an_unreadable_fee_estimate_signs_nothing_and_is_waited_out() {
        let h = harness();
        let swap = started_reverse(&h).await;
        h.flows
            .estimates_down
            .store(true, std::sync::atomic::Ordering::Relaxed);
        h.maker.script(&["transaction.confirmed"]);
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
        assert!(swap.keeps_watching(&err));
        let record = h.store.get("rev-1").await.unwrap().unwrap();
        assert!(!record.state.claim_started, "nothing was handed out");
        assert!(h.flows.claim.lock().unwrap().is_empty());
        assert!(h.flows.rates.lock().unwrap().is_empty());
    }

    #[macros::async_test_all]
    async fn a_claim_whose_fee_would_eat_the_lockup_is_not_started_until_fees_fall() {
        let h = harness_with_options(Arc::new(MemoryStore::new()), FakeFlows::default(), |o| {
            o.fee_policy = Some(FeePolicy {
                liquid_max_sat_per_vb: Some(100.0),
                ..Default::default()
            })
        })
        .unwrap();
        let swap = started_reverse(&h).await;
        *h.flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 50.0)]));
        h.maker.script(&["transaction.confirmed"]);
        // 193 vB at 50 sat/vB is 9650 sat, over 10% of the 49 450 sat lockup.
        let err = swap.tick().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::FeeTooHigh, "{err:?}");
        assert!(swap.keeps_watching(&err));
        let record = h.store.get("rev-1").await.unwrap().unwrap();
        assert!(!record.state.claim_started);
        assert!(h.flows.rates.lock().unwrap().is_empty());

        *h.flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 20.0)]));
        let record = swap.tick().await.unwrap();
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![20.0]);
    }

    /// Starts a reverse swap over `flows` whose claim is already under way,
    /// with `recorded` as the rate its first attempt passed the cap with.
    async fn under_way_claim(flows: FakeFlows, recorded: Option<f64>) -> (Harness, Swap) {
        use std::sync::atomic::Ordering;
        let flows = FakeFlows {
            lockup_funded: true,
            ..flows
        };
        // The swap starts at ordinary rates.
        let estimates = flows.estimates.lock().unwrap().take();
        let down = flows.estimates_down.swap(false, Ordering::Relaxed);
        let h = harness_with_options(Arc::new(MemoryStore::new()), flows, |o| {
            o.fee_policy = Some(FeePolicy {
                liquid_max_sat_per_vb: Some(1000.0),
                ..Default::default()
            })
        })
        .unwrap();
        let swap = started_reverse(&h).await;
        *h.flows.estimates.lock().unwrap() = estimates;
        h.flows.estimates_down.store(down, Ordering::Relaxed);
        let mut record = h.store.get("rev-1").await.unwrap().unwrap();
        record.state.claim_started = true;
        record.state.claim_fee_rate = recorded;
        h.store.put(&record).await.unwrap();
        h.maker.script(&["transaction.confirmed"]);
        (h, swap)
    }

    #[macros::async_test_all]
    async fn a_claim_already_under_way_is_signed_within_a_looser_cap() {
        // 50% of the 49 450 sat lockup at the 193 vB the cap prices a Liquid
        // spend at.
        let capped = 49_450.0 * 0.5 / 193.0;

        // Over the policy's cap, but under way: signed, held to the looser one.
        let flows = FakeFlows::default();
        *flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 1000.0)]));
        let (h, swap) = under_way_claim(flows, Some(0.3)).await;
        let record = swap.tick().await.unwrap();
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![capped]);

        // Never below the rate the first attempt was signed at.
        let (h, swap) = under_way_claim(FakeFlows::default(), Some(0.8)).await;
        swap.tick().await.unwrap();
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.8]);

        // An unreadable estimate gives the recorded rate…
        let down = || FakeFlows {
            estimates_down: true.into(),
            ..Default::default()
        };
        let (h, swap) = under_way_claim(down(), Some(0.8)).await;
        swap.tick().await.unwrap();
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.8]);

        // …or, with none recorded, the ceiling, still under the looser cap.
        let (h, swap) = under_way_claim(down(), None).await;
        let record = swap.tick().await.unwrap();
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![capped]);
    }

    #[macros::async_test_all]
    async fn the_first_claim_attempt_records_its_rate() {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                claim_failures: Mutex::new(1),
                lockup_funded: true,
                ..Default::default()
            },
        );
        let swap = started_reverse(&h).await;
        h.maker.script(&["transaction.confirmed"]);
        swap.tick().await.unwrap_err();
        let record = h.store.get("rev-1").await.unwrap().unwrap();
        assert!(record.state.claim_started);
        assert_eq!(record.state.claim_fee_rate, Some(0.3));
        // The claim that got signed moves it.
        *h.flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 0.5)]));
        swap.tick().await.unwrap();
        let record = h.store.get("rev-1").await.unwrap().unwrap();
        assert_eq!(record.state.claim_fee_rate, Some(0.5));
        assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.3, 0.5]);
    }

    #[macros::async_test_all]
    async fn unknown_ids_are_coded() {
        let err = harness().kaleido.swap("nope").await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapNotFound);
    }

    #[macros::test_all]
    fn assets_round_trip_and_plain_ids_are_checked() {
        let rgb = "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd";
        for (asset, wire, code) in [
            (Asset::BtcOnchain, "bitcoin:BTC".to_string(), "BTC_L1"),
            (Asset::BtcLightning, "lightning:BTC".into(), "BTC_LN"),
            (Asset::BtcLiquid, "liquid:BTC".into(), "BTC_LIQUID"),
            (Asset::UsdtLiquid, "liquid:USDT".into(), "LIQUID_ASSET"),
            (Asset::BtcArkade, "arkade:BTC".into(), "BTC_ARKADE"),
            (Asset::BtcSpark, "spark:BTC".into(), "BTC_SPARK"),
            (
                Asset::RgbOnchain {
                    contract_id: rgb.into(),
                },
                format!("bitcoin:{rgb}"),
                "RGB_L1",
            ),
            (
                Asset::RgbLightning {
                    contract_id: rgb.into(),
                },
                format!("lightning:{rgb}"),
                "RGB_LN",
            ),
            (
                Asset::SparkToken {
                    token_id: "btkn1qtoken".into(),
                },
                "spark:btkn1qtoken".into(),
                "SPARK_SPARK",
            ),
        ] {
            assert_eq!(wire.parse::<Asset>().unwrap(), asset);
            assert_eq!(serde_json::to_value(&asset).unwrap(), wire.as_str());
            assert_eq!(asset.code(), code);
        }
        for bad in [
            "nope",
            "bitcoin:ETH",
            "bitcoin:rgb:",
            "liquid:rgb:x",
            "spark:",
        ] {
            assert!(bad.parse::<Asset>().is_err(), "{bad}");
        }
        assert!(is_plain_id("01M64CAVBFK6T58RWS72GK6AHV"));
        for bad in ["../x", "a/b", "", &"x".repeat(200)] {
            assert!(!is_plain_id(bad), "{bad}");
        }
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[macros::async_test]
    async fn file_store_round_trips_records_and_never_repeats_an_index() {
        let dir = std::env::temp_dir().join(format!("kaleidoswap-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = FileStore::new(&dir);
        assert!(store.list().await.unwrap().is_empty());
        assert_eq!(store.next_index().await.unwrap(), 0);
        assert_eq!(store.next_index().await.unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("index")).unwrap().trim(),
            "2"
        );

        let h = harness_with(Arc::new(MemoryStore::new()), FakeFlows::default());
        let q = reverse_quote(&h).await;
        let swap = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let record = swap.record();
        assert!(store.create(&record).await.unwrap());
        let mut replacement = record.clone();
        replacement.raw_status = "replacement".into();
        assert!(!store.create(&replacement).await.unwrap());
        let back = store.get("rev-1").await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&record).unwrap()
        );
        store.put(&replacement).await.unwrap();
        let updated = store.get("rev-1").await.unwrap().unwrap();
        assert_eq!(updated.raw_status, "replacement");
        store.put(&record).await.unwrap();
        assert_eq!(store.list().await.unwrap().len(), 1);
        assert!(store.get("missing").await.unwrap().is_none());
        for bad in ["../escape", "a/b", ".hidden"] {
            assert_eq!(
                store.get(bad).await.unwrap_err().code,
                SwapErrorCode::StoreFailed
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("rev-1.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Concurrent writes of one record never share a temporary file, so the
        // record on disk is always a whole one.
        let store = Arc::new(store);
        let writers: Vec<_> = (0..16)
            .map(|_| {
                let (store, record) = (store.clone(), record.clone());
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        store
                            .write(
                                "rev-1.json",
                                &serde_json::to_string_pretty(&record).unwrap(),
                            )
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        assert!(
            store.get("rev-1").await.unwrap().is_some(),
            "the record is still whole"
        );
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(leftovers, 0, "no temporary file is left behind");

        // A second instance on the same directory continues the counter.
        assert_eq!(FileStore::new(&dir).next_index().await.unwrap(), 2);

        // A counter that went back does not hand out an index again.
        std::fs::write(dir.join("index"), "0").unwrap();
        assert_eq!(store.next_index().await.unwrap(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[test]
    fn file_store_instances_on_one_directory_never_share_an_index() {
        let dir =
            std::env::temp_dir().join(format!("kaleidoswap-store-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let takers: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let store = FileStore::new(&dir);
                    (0..10)
                        .map(|_| {
                            tokio::runtime::Builder::new_current_thread()
                                .build()
                                .unwrap()
                                .block_on(store.next_index())
                                .unwrap()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all: Vec<u64> = takers.into_iter().flat_map(|t| t.join().unwrap()).collect();
        all.sort();
        let len = all.len();
        all.dedup();
        assert_eq!(all.len(), len, "an index was handed out twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    #[test]
    fn file_store_instances_create_one_record() {
        let dir = std::env::temp_dir().join(format!(
            "kaleidoswap-store-create-shared-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let h = harness();
        let record = {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(started_reverse(&h)).record()
        };
        let creators: Vec<_> = (0..8)
            .map(|_| {
                let (dir, record) = (dir.clone(), record.clone());
                std::thread::spawn(move || {
                    let store = FileStore::new(dir);
                    tokio::runtime::Builder::new_current_thread()
                        .build()
                        .unwrap()
                        .block_on(store.create(&record))
                        .unwrap()
                })
            })
            .collect();
        let created = creators
            .into_iter()
            .map(|creator| creator.join().unwrap())
            .filter(|created| *created)
            .count();
        assert_eq!(created, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[macros::async_test_all]
    async fn start_skips_an_index_a_stored_record_already_uses() {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        started_reverse(&first).await;
        // The same records under a store whose counter starts over.
        let rebuilt = Arc::new(MemoryStore::new());
        for record in store.list().await.unwrap() {
            rebuilt.put(&record).await.unwrap();
        }
        let h = harness_with(rebuilt, FakeFlows::default());
        *h.maker.reverse_id.lock().unwrap() = "rev-2".into();
        let swap = started_reverse(&h).await;
        assert_eq!(swap.record().state.swap_index, 1);
    }

    #[macros::async_test_all]
    async fn mnemonic_signer_derives_what_the_master_key_derives() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let master = SwapMasterKey::from_mnemonic(mnemonic, None, Network::Signet).unwrap();
        let signer = MnemonicSigner::from_swap_mnemonic(mnemonic, None, Network::Signet).unwrap();
        let keys = master.derive_swapkey(7).unwrap();
        assert_eq!(signer.public_key(7).await.unwrap(), keys.public_key());
        let signature = signer.sign_schnorr(7, [1; 32]).await.unwrap();
        Secp256k1::new()
            .verify_schnorr(
                &signature,
                &bitcoin::secp256k1::Message::from_digest([1; 32]),
                &keys.x_only_public_key().0,
            )
            .unwrap();
        assert_eq!(
            signer.derive_preimage(7).await.unwrap().sha256,
            Preimage::from_swap_key(&master.derive_swapkey(7).unwrap()).sha256
        );
    }
}
