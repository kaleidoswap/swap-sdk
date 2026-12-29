//! A swap as the store holds it, and what the caller acts on.

use serde::{Deserialize, Serialize};

use crate::network::{LiquidChain, Network};
use crate::swaps::boltz::{CreateReverseResponse, CreateSubmarineResponse};

use super::asset::Asset;
use super::quote::Protocol;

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
    /// into the signer's preimage for `swap_index` (see [`swap_preimage`](super::signer::swap_preimage)),
    /// so that the preimage depends on more than the index. `None` on
    /// submarine swaps and on reverse records written before it was kept,
    /// whose preimage is the signer's as is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preimage_salt: Option<String>,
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

/// What [`SwapFlows::lockup_spender`](super::flows::SwapFlows::lockup_spender) finds spending a swap's lockup.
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
pub(super) fn btc_decimal_to_sat(value: &str) -> Option<u64> {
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
pub(super) fn checked_bip21(
    from: &Asset,
    network: Network,
    r: &CreateSubmarineResponse,
) -> Option<String> {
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
