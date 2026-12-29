//! The names the [`crate::rgb_onchain`] methods had before 0.21.0. UniFFI cannot
//! alias a type, so each package adds the old type names itself
//! (`kaleidoswap/_deprecated.py`, `scripts/alias-renamed-types.mjs`). Delete
//! this file and those two to remove them.

use std::collections::HashMap;

use kaleidoswap::rgb::onchain::{
    RgbOnchainOutpoint, RgbOnchainPair, RgbOnchainQuoteExpectations, RgbOnchainQuoteRequest,
    RgbOnchainSwapStatus,
};

use crate::boltz::{Error, SwapClient};
use crate::rgb_onchain::{RgbOnchainCompletion, RgbOnchainProposal, RgbOnchainQuote};

#[uniffi::export(async_runtime = "tokio")]
impl SwapClient {
    /// @deprecated Renamed to `rgb_onchain_pairs`.
    #[uniffi::method]
    pub async fn get_atomic_pairs(
        &self,
    ) -> Result<HashMap<String, HashMap<String, RgbOnchainPair>>, Error> {
        self.rgb_onchain_pairs().await
    }

    /// @deprecated Renamed to `rgb_onchain_quote`.
    #[uniffi::method]
    pub async fn atomic_quote(
        &self,
        request: RgbOnchainQuoteRequest,
        expectations: RgbOnchainQuoteExpectations,
        now_secs: u64,
    ) -> Result<RgbOnchainQuote, Error> {
        self.rgb_onchain_quote(request, expectations, now_secs)
            .await
    }

    /// @deprecated Renamed to `rgb_onchain_request`.
    #[uniffi::method]
    pub async fn atomic_request(
        &self,
        swap_id: String,
        request_json: String,
        wallet_outpoints: Vec<RgbOnchainOutpoint>,
    ) -> Result<RgbOnchainProposal, Error> {
        self.rgb_onchain_request(swap_id, request_json, wallet_outpoints)
            .await
    }

    /// @deprecated Renamed to `rgb_onchain_complete`.
    #[uniffi::method]
    pub async fn atomic_complete(
        &self,
        swap_id: String,
        completion_json: String,
    ) -> Result<RgbOnchainCompletion, Error> {
        self.rgb_onchain_complete(swap_id, completion_json).await
    }

    /// @deprecated Renamed to `rgb_onchain_swap`.
    #[uniffi::method]
    pub async fn get_atomic_swap(&self, swap_id: String) -> Result<RgbOnchainSwapStatus, Error> {
        self.rgb_onchain_swap(swap_id).await
    }
}
