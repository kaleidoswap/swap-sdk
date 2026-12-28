//! The Arkade Intents corridor: discovery card, quotes and status.

use crate::boltz::BoltzClient;
use crate::convert::*;
use ::kaleidoswap::corridor;
use wasm_bindgen::prelude::*;

// The card uses the maker's snake_case wire names and decimal amount strings.
// Keep the direct client method typed, as well as the TypeScript facade.
#[wasm_bindgen(typescript_custom_section)]
const CORRIDOR_CARD_TYPES: &str = r#"
/** Unverified: sig has NOT been checked against discovery_pubkey. */
export interface CorridorCard {
  version: number;
  name: string;
  discovery_pubkey: string;
  transports: { nostr: { relays: string[] } };
  markets: CorridorCardMarket[];
  /** Unverified signature; does not establish authenticity or trust. */
  sig: string;
}

export interface CorridorCardAsset {
  id: string;
  name: string;
  ticker: string;
  decimals: number;
}

export interface CorridorCardMarket {
  pair: string;
  base_asset: CorridorCardAsset;
  quote_asset: CorridorCardAsset;
  quote_corridor: string;
  fee_bps: number;
  /** Decimal strings in the asset's smallest unit, matching the maker wire. */
  min_base_amount: string;
  max_base_amount: string;
  min_quote_amount: string;
  max_quote_amount: string;
}

"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "CorridorCard | null")]
    pub type CorridorCardResult;
}

/// A fresh Intents-corridor `rfq_id`: 32 random bytes, hex. Generate once per
/// negotiation and carry it — every status read is keyed by it.
#[wasm_bindgen(js_name = newRfqId)]
pub fn new_rfq_id() -> String {
    corridor::new_rfq_id()
}

#[wasm_bindgen]
impl BoltzClient {
    // ---- Arkade Intents corridor (`/v1`) -----------------------------------
    //
    // Payloads cross in the corridor's own snake_case vocabulary, not the
    // camelCase of the Boltz DTOs above: a quote from here is structurally the
    // `RfqQuote` that `@arkade-os/swap`'s `assertFundable`,
    // `verifyLockupAddress` and `deriveLightningReceive` take, so a caller can
    // hand it straight across without a field-by-field rename. 64-bit amounts
    // and timestamps arrive as `bigint`, like every other u64 at this boundary.

    /// The origin the corridor hangs off — this client's `/v2` base with the
    /// suffix removed. Throws for a base that does not end in `/v2`.
    #[wasm_bindgen(getter, js_name = corridorUrl)]
    pub fn corridor_url(&self) -> Result<String, JsValue> {
        self.inner.corridor_root().map_err(core_err)
    }

    /// Fetch the signed discovery document. Null means no live card (404).
    /// Signature verification and trust decisions remain the caller's responsibility.
    #[wasm_bindgen(js_name = corridorCard)]
    pub async fn corridor_card(&self) -> Result<CorridorCardResult, JsValue> {
        match self.inner.corridor_card().await.map_err(core_err)? {
            Some(card) => Ok(to_js(&card)?.unchecked_into()),
            None => Ok(JsValue::NULL.unchecked_into()),
        }
    }

    /// Exact unverified card JSON for lossless verification. 404 is undefined.
    /// Hash the maker's compact ordered JSON without sig, preserving all fields.
    #[wasm_bindgen(js_name = corridorCardRaw)]
    pub async fn corridor_card_raw(&self) -> Result<Option<String>, JsValue> {
        self.inner.corridor_card_raw().await.map_err(core_err)
    }

    /// `POST /v1/swap` with an envelope already built. Resolves to an
    /// `rfq_quote` **or** an `rfq_refusal` — read `type`; a refusal is the
    /// maker's answer, not a failure.
    #[wasm_bindgen(js_name = requestRfq)]
    pub async fn request_rfq(&self, request: JsValue) -> Result<JsValue, JsValue> {
        let request: corridor::RfqRequest = from_js(request)?;
        to_js(&self.inner.request_rfq(&request).await.map_err(core_err)?)
    }

    /// Quote `arkade:BTC->lightning:BTC`: the trader funds an Arkade lockup for
    /// the maker to pay the invoice from.
    #[wasm_bindgen(js_name = quoteLightningSend)]
    pub async fn quote_lightning_send(&self, request: JsValue) -> Result<JsValue, JsValue> {
        let request: corridor::LightningSendRequest = from_js(request)?;
        to_js(
            &self
                .inner
                .quote_lightning_send(&request)
                .await
                .map_err(core_err)?,
        )
    }

    /// Quote `lightning:BTC->arkade:BTC`: the maker mints a hold invoice and
    /// locks on Arkade once it is paid, for the trader to claim.
    #[wasm_bindgen(js_name = quoteLightningReceive)]
    pub async fn quote_lightning_receive(&self, request: JsValue) -> Result<JsValue, JsValue> {
        let request: corridor::LightningReceiveRequest = from_js(request)?;
        to_js(
            &self
                .inner
                .quote_lightning_receive(&request)
                .await
                .map_err(core_err)?,
        )
    }

    /// `GET /v1/rfq/{rfqId}`. Resolves to `null` for an id the maker never
    /// issued. Poll until `state` is terminal (`settled`, `refused`,
    /// `expired`, `refunded`, `stuck`).
    #[wasm_bindgen(js_name = rfqStatus)]
    pub async fn rfq_status(&self, rfq_id: StringArg) -> Result<JsValue, JsValue> {
        let rfq_id = str_arg(rfq_id, "rfqId")?;
        match self.inner.rfq_status(&rfq_id).await.map_err(core_err)? {
            Some(status) => to_js(&status),
            None => Ok(JsValue::NULL),
        }
    }
}
