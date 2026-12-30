//! RGB wallet adapter: claim or refund a USDT-RGB HTLC swap. These are helpers
//! to integrate, not a live swap; running it prints that and exits.
//!
//! The wallet implements the rgb-lib calls; the SDK never links rgb-lib. Create
//! the swap with `CreatePins::rgb_contract_id` set. Before claiming, rgb-lib
//! must accept the maker's lock consignment and see its confirmations. Pass the
//! accepted colored lock transaction in `params.lockup_tx`, both ways.

// Nothing here is called: an application calls `finalize_rgb_claim` or
// `finalize_rgb_refund` with its own wallet.
#![allow(dead_code)]

use kaleidoswap::error::Error;
use kaleidoswap::rgb::{ColoredRgbPsbt, FinalizedRgbSpend, RgbPsbtTemplate};
use kaleidoswap::swaps::{RgbPsbtParams, SwapScript};
use kaleidoswap::util::secrets::Preimage;
use kaleidoswap::Keypair;

trait RgbWalletAdapter {
    /// Add spendable BTC fee inputs and change to an uncolored PSBT. Sign
    /// nothing yet.
    async fn fund_bitcoin_psbt(&self, template: &RgbPsbtTemplate) -> Result<String, Error>;

    /// Call rgb-lib's `psbt_op_prepare_with_expiry` with the template's swap
    /// outpoint and asset id, and `{ payment_output_index: amount }` as the
    /// output map. Return the colored PSBT with rgb-lib's actual allocations,
    /// not the template's, and the operation id.
    async fn color_psbt(
        &self,
        template: &RgbPsbtTemplate,
    ) -> Result<(ColoredRgbPsbt, String), Error>;
}

/// Claim the maker's lock of a reverse swap, after rgb-lib has accepted its
/// consignment and seen its confirmations.
async fn finalize_rgb_claim(
    script: &SwapScript,
    params: RgbPsbtParams<'_>,
    wallet: &impl RgbWalletAdapter,
    claim_key: &Keypair,
    preimage: &Preimage,
) -> Result<(FinalizedRgbSpend, String), Error> {
    let mut spend = script.prepare_rgb_claim(params).await?;
    if spend.template().requires_funding {
        spend = spend.fund(&wallet.fund_bitcoin_psbt(&spend.template()).await?)?;
    }
    let (colored, operation_id) = wallet.color_psbt(&spend.template()).await?;
    let finalized = spend.finalize_claim(colored, claim_key, preimage)?;
    Ok((finalized, operation_id))
}

/// Refund our lock of a submarine swap after its timeout. Use
/// `RgbSpendFunding::CallerInputs` when the lock's sats cannot pay the fee.
async fn finalize_rgb_refund(
    script: &SwapScript,
    params: RgbPsbtParams<'_>,
    wallet: &impl RgbWalletAdapter,
    refund_key: &Keypair,
) -> Result<(FinalizedRgbSpend, String), Error> {
    let mut spend = script.prepare_rgb_refund(params).await?;
    if spend.template().requires_funding {
        spend = spend.fund(&wallet.fund_bitcoin_psbt(&spend.template()).await?)?;
    }
    let (colored, operation_id) = wallet.color_psbt(&spend.template()).await?;
    let finalized = spend.finalize_refund(colored, refund_key)?;
    Ok((finalized, operation_id))
}

// After these helpers: sign and finalize the wallet's fee inputs, preserving
// the SDK's HTLC witness. Persist the operation and the spend, then
// `psbt_op_mark_broadcast`, broadcast, `psbt_op_apply` and
// `psbt_op_provide_receive_consignment`. A refund waits for the timeout; a
// claim must confirm before it.

fn main() {
    println!("helpers for an rgb-lib wallet, not a live swap: read examples/advanced/rgb_htlc.rs");
}
