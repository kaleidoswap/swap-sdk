//! The names [`crate::swaps::rgb::onchain`] had before 0.21.0.
//!
//! Every swap in this crate is atomic, so `atomic` did not say which kind this
//! module held. Each name here is a deprecated alias of its replacement; delete
//! this file to remove them.

use serde_json::Value;

use crate::error::Error;
use crate::swaps::boltz::BoltzApiClientV2;
use crate::swaps::rgb::onchain;

#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainAmountDirection`"
)]
pub type AtomicAmountDirection = onchain::RgbOnchainAmountDirection;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainQuoteRequest`"
)]
pub type AtomicQuoteRequest = onchain::RgbOnchainQuoteRequest;
#[deprecated(since = "0.21.0", note = "renamed to `rgb::onchain::RgbOnchainQuote`")]
pub type AtomicQuote = onchain::RgbOnchainQuote;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainQuoteExpectations`"
)]
pub type AtomicQuoteExpectations = onchain::RgbOnchainQuoteExpectations;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainOutpoint`"
)]
pub type AtomicOutpoint = onchain::RgbOnchainOutpoint;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainProposal`"
)]
pub type AtomicProposal = onchain::RgbOnchainProposal;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainCompletion`"
)]
pub type AtomicCompletion = onchain::RgbOnchainCompletion;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainSwapState`"
)]
pub type AtomicSwapState = onchain::RgbOnchainSwapState;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainSwapStatus`"
)]
pub type AtomicSwapStatus = onchain::RgbOnchainSwapStatus;
#[deprecated(since = "0.21.0", note = "renamed to `rgb::onchain::RgbOnchainPair`")]
pub type AtomicPair = onchain::RgbOnchainPair;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainPairLimits`"
)]
pub type AtomicPairLimits = onchain::RgbOnchainPairLimits;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RgbOnchainPairFees`"
)]
pub type AtomicPairFees = onchain::RgbOnchainPairFees;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::GetRgbOnchainPairsResponse`"
)]
pub type GetAtomicPairsResponse = onchain::GetRgbOnchainPairsResponse;

#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RGB_ONCHAIN_BTC_TO_USDT_RGB`"
)]
pub const ATOMIC_BTC_TO_USDT_RGB: &str = onchain::RGB_ONCHAIN_BTC_TO_USDT_RGB;
#[deprecated(
    since = "0.21.0",
    note = "renamed to `rgb::onchain::RGB_ONCHAIN_USDT_RGB_TO_BTC`"
)]
pub const ATOMIC_USDT_RGB_TO_BTC: &str = onchain::RGB_ONCHAIN_USDT_RGB_TO_BTC;

#[deprecated(
    since = "0.21.0",
    note = "moved to `rgb::onchain::check_wallet_outpoints`"
)]
pub fn check_wallet_outpoints(
    request: &Value,
    wallet: &[onchain::RgbOnchainOutpoint],
) -> Result<(), Error> {
    onchain::check_wallet_outpoints(request, wallet)
}

impl BoltzApiClientV2 {
    #[deprecated(since = "0.21.0", note = "renamed to `rgb_onchain_pairs`")]
    pub async fn atomic_pairs(&self) -> Result<onchain::GetRgbOnchainPairsResponse, Error> {
        self.rgb_onchain_pairs().await
    }

    #[deprecated(since = "0.21.0", note = "renamed to `rgb_onchain_quote`")]
    pub async fn atomic_quote(
        &self,
        request: &onchain::RgbOnchainQuoteRequest,
        expect: &onchain::RgbOnchainQuoteExpectations,
        now: u64,
    ) -> Result<onchain::RgbOnchainQuote, Error> {
        self.rgb_onchain_quote(request, expect, now).await
    }

    #[deprecated(since = "0.21.0", note = "renamed to `rgb_onchain_request`")]
    pub async fn atomic_request(
        &self,
        id: &str,
        request: &Value,
        wallet_outpoints: &[onchain::RgbOnchainOutpoint],
    ) -> Result<onchain::RgbOnchainProposal, Error> {
        self.rgb_onchain_request(id, request, wallet_outpoints)
            .await
    }

    #[deprecated(since = "0.21.0", note = "renamed to `rgb_onchain_complete`")]
    pub async fn atomic_complete(
        &self,
        id: &str,
        completion: &Value,
    ) -> Result<onchain::RgbOnchainCompletion, Error> {
        self.rgb_onchain_complete(id, completion).await
    }

    #[deprecated(since = "0.21.0", note = "renamed to `rgb_onchain_swap`")]
    pub async fn atomic_swap(&self, id: &str) -> Result<onchain::RgbOnchainSwapStatus, Error> {
        self.rgb_onchain_swap(id).await
    }
}
