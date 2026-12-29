//! Reverse swap with the engine: a Lightning payment -> on-chain BTC.
//!
//! The maker locks bitcoin once its hold invoice is paid, and we claim it with
//! the preimage. Every step is the caller's: pin the pair card, create, check
//! the timeout against our own chain tip, persist, then claim on confirmation.
//! The only manual step is paying the printed invoice.
//! `examples/simple/reverse.rs` is a reverse swap through `KaleidoSwap`.
//!
//! ```text
//! KALEIDO_SWAP_MNEMONIC="…12 words…" BTC_CLAIM_ADDRESS="tb1…" \
//!   cargo run --example advanced_reverse
//! ```

mod common;

use anyhow::{Context, Result};
use kaleidoswap::boltz::CreateReverseRequest;
use kaleidoswap::fees::Fee;
use kaleidoswap::network::{BitcoinChain, BitcoinClient, Chain};
use kaleidoswap::swaps::{
    ChainClient, CreatePins, SwapScript, SwapTransactionParams, TransactionOptions,
};
use kaleidoswap::util::secrets::Preimage;
use kaleidoswap::PublicKey;

use common::{
    api_client, bitcoin_address, bitcoin_esplora, network, optional_u64, save_swap, sdk, swap_key,
    wait_for_status,
};

/// Blocks the lockup must have left before its timeout when we pay: room to
/// confirm, then the claim path's own safety margin.
const MIN_TIMEOUT_HEADROOM_BLOCKS: u32 = 12;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let network = network()?;
    let bitcoin = Chain::Bitcoin(BitcoinChain::from(network));
    let api = api_client(network)?;
    let amount = optional_u64("INVOICE_AMOUNT_SATS", 50_000)?;
    let claim_address = bitcoin_address("BTC_CLAIM_ADDRESS", network)?;
    let (swap_index, claim_key) = swap_key(network)?;
    let claim_public_key = PublicKey::new(claim_key.public_key());
    let preimage = Preimage::from_swap_key(&claim_key);

    // Passing the card's hash back is what holds the maker to these terms.
    let pairs = sdk(api.get_reverse_pairs().await, "fetch reverse pairs")?;
    let card = pairs
        .get("BTC", "BTC")
        .context("the maker does not advertise the BTC -> BTC reverse pair")?;
    sdk(
        card.limits.within(amount),
        "check the amount against the pair limits",
    )?;

    // Returns only a response whose invoice carries our amount and payment
    // hash, and whose lockup our key can claim. Never pay without that.
    let response = sdk(
        api.create_reverse_swap(
            &CreateReverseRequest {
                from: "BTC".to_owned(),
                to: "BTC".to_owned(),
                claim_public_key,
                invoice: None,
                invoice_amount: Some(amount),
                onchain_amount: None,
                preimage_hash: Some(preimage.sha256),
                pair_hash: Some(card.hash.clone()),
                description: None,
                description_hash: None,
                address: None,
                address_signature: None,
                referral_id: None,
                webhook: None,
                claim_fee_output: None,
            },
            bitcoin,
            bitcoin,
            &CreatePins::default(),
        )
        .await,
        "create the reverse swap",
    )?;

    // The maker refunds its lockup at the timeout. Check it against our own
    // chain tip, never the maker's: a nearly mature lockup is not one to pay.
    let esplora = bitcoin_esplora(network);
    let tip = sdk(esplora.get_tip_height().await, "read the chain tip")?;
    sdk(
        response.validate_timeout_headroom(tip, MIN_TIMEOUT_HEADROOM_BLOCKS),
        "check the lockup timeout",
    )?;
    let invoice = response
        .invoice
        .as_deref()
        .context("the reverse response carries no invoice")?;
    let saved = save_swap(network, swap_index, &response.id, &response)?;

    println!("swap id:    {}", response.id);
    println!("swap index: {swap_index}  (never reuse it)");
    println!("saved to:   {}", saved.display());
    println!("\nPay this invoice ({amount} sat):\n\n{invoice}\n");
    println!("Waiting for the maker's lockup to confirm.");
    wait_for_status(&api, &response.id, "transaction.confirmed").await?;

    // The claim reveals the preimage, so `construct_claim` checks the lockup on
    // our chain client first: confirmed, and clear of the timeout. The maker
    // co-signs a key-path claim; the script path needs nothing from it.
    let chain_client = ChainClient::new().with_bitcoin(esplora);
    let script = sdk(
        SwapScript::reverse_from_swap_resp(bitcoin, &response, claim_public_key),
        "rebuild the reverse script",
    )?;
    let params = |cooperative: bool| {
        let mut options = TransactionOptions::default().with_cooperative(cooperative);
        if let Some(auth) = response.swap_auth.clone() {
            options = options.with_swap_auth(auth);
        }
        SwapTransactionParams {
            keys: claim_key,
            output_address: claim_address.clone(),
            fee: Fee::Relative(2.0),
            swap_id: response.id.clone(),
            chain_client: &chain_client,
            boltz_api: &api,
            options: Some(options),
        }
    };
    let claim = match script.construct_claim(&preimage, params(true)).await {
        Ok(tx) => tx,
        Err(error) => {
            println!("cooperative claim unavailable ({error}); claiming by script path");
            sdk(
                script.construct_claim(&preimage, params(false)).await,
                "build the claim",
            )?
        }
    };
    let txid = sdk(chain_client.broadcast_tx(&claim).await, "broadcast claim")?;
    println!("\nclaim broadcast: {txid}");

    // The maker settles the hold invoice once it sees the preimage on chain.
    wait_for_status(&api, &response.id, "invoice.settled").await?;
    println!(
        "\nDone: {} sat claimed to {claim_address}",
        response.onchain_amount
    );
    Ok(())
}
