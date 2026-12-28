use crate::convert::*;
use wasm_bindgen::prelude::*;

/// Resolve a Lightning address or encoded LNURL-pay request to a fixed-amount
/// BOLT11 invoice. amountSat is a positive bigint in whole satoshis. Contacts
/// the provider and its advertised callback; does not pay or create a swap.
#[wasm_bindgen(js_name = resolveLightningAddress)]
pub async fn resolve_lightning_address(
    address: StringArg,
    amount_sat: BigIntArg,
) -> Result<String, JsValue> {
    let address = str_arg(address, "address")?;
    let amount_sat = opt_u64_arg(Some(amount_sat), "amountSat")?
        .filter(|amount| *amount > 0 && amount.checked_mul(1_000).is_some())
        .ok_or_else(|| arg_err("amountSat must be positive and fit in millisatoshis"))?;
    ::kaleidoswap::util::lnurl::resolve_lightning_address(&address, amount_sat)
        .await
        .map_err(core_err)
}
