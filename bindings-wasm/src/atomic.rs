//! The names the [`crate::rgb_onchain`] methods had before 0.21.0. Delete this
//! file to remove them.

use crate::boltz::BoltzClient;
use crate::convert::*;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
impl BoltzClient {
    /// @deprecated Renamed to `rgbOnchainPairs`.
    #[wasm_bindgen(js_name = atomicPairs)]
    pub async fn atomic_pairs(&self) -> Result<JsValue, JsValue> {
        self.rgb_onchain_pairs().await
    }

    /// @deprecated Renamed to `rgbOnchainQuote`.
    #[wasm_bindgen(js_name = atomicQuote)]
    pub async fn atomic_quote(
        &self,
        request: JsValue,
        expectations: JsValue,
        now_secs: u64,
    ) -> Result<JsValue, JsValue> {
        self.rgb_onchain_quote(request, expectations, now_secs)
            .await
    }

    /// @deprecated Renamed to `rgbOnchainRequest`.
    #[wasm_bindgen(js_name = atomicRequest)]
    pub async fn atomic_request(
        &self,
        swap_id: StringArg,
        request_json: StringArg,
        wallet_outpoints: JsValue,
    ) -> Result<JsValue, JsValue> {
        self.rgb_onchain_request(swap_id, request_json, wallet_outpoints)
            .await
    }

    /// @deprecated Renamed to `rgbOnchainComplete`.
    #[wasm_bindgen(js_name = atomicComplete)]
    pub async fn atomic_complete(
        &self,
        swap_id: StringArg,
        completion_json: StringArg,
    ) -> Result<JsValue, JsValue> {
        self.rgb_onchain_complete(swap_id, completion_json).await
    }

    /// @deprecated Renamed to `rgbOnchainSwap`.
    #[wasm_bindgen(js_name = atomicSwap)]
    pub async fn atomic_swap(&self, swap_id: StringArg) -> Result<JsValue, JsValue> {
        self.rgb_onchain_swap(swap_id).await
    }
}
