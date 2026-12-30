//! Python and React Native surface for on-chain BTC <-> USDT-RGB swaps — the
//! maker's `/v2/swap/atomic` wire. Mirrors `kaleidoswap::rgb::onchain`; see
//! that module for the flow and for what `verify` checks.
//!
//! rgb-lib's offer, request, proposal and completion cross as JSON text, as
//! the wallet's rgb-lib bindings take and return them.

use std::collections::HashMap;

use kaleidoswap::rgb::onchain::{
    self, RgbOnchainAmountDirection, RgbOnchainOutpoint, RgbOnchainPair, RgbOnchainPairFees,
    RgbOnchainPairLimits, RgbOnchainQuoteExpectations, RgbOnchainQuoteRequest, RgbOnchainSwapState,
    RgbOnchainSwapStatus,
};

use crate::boltz::{Error, SwapClient};

#[uniffi::remote(Enum)]
pub enum RgbOnchainAmountDirection {
    From,
    To,
}

#[uniffi::remote(Enum)]
pub enum RgbOnchainSwapState {
    Created,
    Requested,
    Proposed,
    Mempool,
    Confirmed,
    Claimed,
    Expired,
    Cancelled,
    Failed,
}

#[uniffi::remote(Record)]
pub struct RgbOnchainQuoteRequest {
    pub pair: String,
    pub amount: u64,
    pub direction: RgbOnchainAmountDirection,
}

#[uniffi::remote(Record)]
pub struct RgbOnchainQuoteExpectations {
    pub asset_id: String,
    pub bitcoin_network: String,
    pub proxy_url: Option<String>,
    pub max_network_fee_sat: Option<u64>,
    /// Bounds only the fee the maker declares, not the rate: use
    /// `min_to_amount` / `max_from_amount` for price protection.
    pub max_service_fee: Option<u64>,
    pub min_to_amount: Option<u64>,
    pub max_from_amount: Option<u64>,
    pub max_offer_ttl_secs: Option<u64>,
    pub max_rgb_output_sat: Option<u64>,
}

#[uniffi::remote(Record)]
pub struct RgbOnchainOutpoint {
    pub txid: String,
    pub vout: u32,
}

#[uniffi::remote(Record)]
pub struct RgbOnchainSwapStatus {
    pub id: String,
    pub pair: String,
    pub status: RgbOnchainSwapState,
    pub state: String,
    pub from_amount: u64,
    pub to_amount: u64,
    pub asset_id: String,
    pub network_fee_sat: u64,
    pub txid: Option<String>,
    pub confirmations: u32,
    pub expires_at: i64,
    pub offer_expires_at: i64,
    pub created_at: i64,
}

#[uniffi::remote(Record)]
pub struct RgbOnchainPairLimits {
    pub minimal: u64,
    pub maximal: u64,
}

#[uniffi::remote(Record)]
pub struct RgbOnchainPairFees {
    pub percentage: f64,
    pub miner_fees: u64,
}

#[uniffi::remote(Record)]
pub struct RgbOnchainPair {
    pub hash: String,
    pub rate: f64,
    pub limits: RgbOnchainPairLimits,
    pub fees: RgbOnchainPairFees,
}

/// A verified quote. `offer_json` is rgb-lib's `OnchainSwapOffer`, for the
/// wallet's `accept_swap_offer`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RgbOnchainQuote {
    pub id: String,
    pub pair: String,
    pub direction: RgbOnchainAmountDirection,
    pub from_amount: u64,
    pub to_amount: u64,
    pub asset_id: String,
    pub network_fee_sat: u64,
    pub service_fee: u64,
    pub expires_at: i64,
    pub offer_expires_at: i64,
    pub offer_json: String,
}

impl From<onchain::RgbOnchainQuote> for RgbOnchainQuote {
    fn from(q: onchain::RgbOnchainQuote) -> Self {
        Self {
            id: q.id,
            pair: q.pair,
            direction: q.direction,
            from_amount: q.from_amount,
            to_amount: q.to_amount,
            asset_id: q.asset_id,
            network_fee_sat: q.network_fee_sat,
            service_fee: q.service_fee,
            expires_at: q.expires_at,
            offer_expires_at: q.offer_expires_at,
            offer_json: q.offer.to_string(),
        }
    }
}

/// The maker's unsigned `OnchainSwapProposal`, for the wallet's
/// `complete_swap_proposal`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RgbOnchainProposal {
    pub id: String,
    pub status: String,
    pub proposal_json: String,
    /// The coins the proposal says are the maker's. None is one of the
    /// `wallet_outpoints` given to `rgb_onchain_request`, and none repeats.
    pub maker_inputs: Vec<RgbOnchainOutpoint>,
}

/// The broadcast swap. `completion_json` is the finalized
/// `OnchainSwapCompletion`, for the wallet's `accept_swap_transfers`.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RgbOnchainCompletion {
    pub id: String,
    pub status: String,
    pub txid: String,
    pub completion_json: String,
}

fn message(json: &str, name: &str) -> Result<serde_json::Value, Error> {
    serde_json::from_str(json).map_err(|e| Error::Generic(format!("{name} is not JSON: {e}")))
}

#[uniffi::export(async_runtime = "tokio")]
impl SwapClient {
    /// `GET /v2/swap/atomic/pairs`: from currency -> to currency -> card.
    #[uniffi::method]
    pub async fn rgb_onchain_pairs(
        &self,
    ) -> Result<HashMap<String, HashMap<String, RgbOnchainPair>>, Error> {
        Ok(self.inner.rgb_onchain_pairs().await?.pairs)
    }

    /// Quote an on-chain RGB swap and verify it against `request` and
    /// `expectations` at `now_secs` (unix seconds).
    #[uniffi::method]
    pub async fn rgb_onchain_quote(
        &self,
        request: RgbOnchainQuoteRequest,
        expectations: RgbOnchainQuoteExpectations,
        now_secs: u64,
    ) -> Result<RgbOnchainQuote, Error> {
        Ok(self
            .inner
            .rgb_onchain_quote(&request, &expectations, now_secs)
            .await?
            .into())
    }

    /// Post the wallet's `OnchainSwapRequest` JSON; returns the maker's
    /// unsigned proposal.
    ///
    /// `wallet_outpoints` is every outpoint the wallet holds (rgb-lib's
    /// `list_unspents`). A proposal listing any of them as the maker's is
    /// refused: rgb-lib before kaleidoswap/rgb-lib#18 would sign it away.
    #[uniffi::method]
    pub async fn rgb_onchain_request(
        &self,
        swap_id: String,
        request_json: String,
        wallet_outpoints: Vec<RgbOnchainOutpoint>,
    ) -> Result<RgbOnchainProposal, Error> {
        let request = message(&request_json, "request_json")?;
        let answer = self
            .inner
            .rgb_onchain_request(&swap_id, &request, &wallet_outpoints)
            .await?;
        Ok(RgbOnchainProposal {
            id: answer.id,
            status: answer.status,
            proposal_json: answer.proposal.to_string(),
            maker_inputs: answer.maker_inputs,
        })
    }

    /// Post the wallet's signed `OnchainSwapCompletion` JSON; the maker signs
    /// last and broadcasts.
    #[uniffi::method]
    pub async fn rgb_onchain_complete(
        &self,
        swap_id: String,
        completion_json: String,
    ) -> Result<RgbOnchainCompletion, Error> {
        let completion = message(&completion_json, "completion_json")?;
        let answer = self
            .inner
            .rgb_onchain_complete(&swap_id, &completion)
            .await?;
        Ok(RgbOnchainCompletion {
            id: answer.id,
            status: answer.status,
            txid: answer.txid,
            completion_json: answer.completion.to_string(),
        })
    }

    /// `GET /v2/swap/atomic/{id}`. Poll until the status is terminal.
    #[uniffi::method]
    pub async fn rgb_onchain_swap(&self, swap_id: String) -> Result<RgbOnchainSwapStatus, Error> {
        Ok(self.inner.rgb_onchain_swap(&swap_id).await?)
    }
}
