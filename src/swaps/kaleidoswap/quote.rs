//! Quotes: what the caller asks for, and what the maker's pair card gives.

use serde::{Deserialize, Serialize};

use super::asset::Asset;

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
