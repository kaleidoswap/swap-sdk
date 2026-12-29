//! Submarine swap with the engine: on-chain BTC -> a Lightning invoice.
//!
//! You lock bitcoin, the maker pays the invoice and claims the lockup. Every
//! step is the caller's: pin the pair card, create, persist, fund, and refund
//! if the maker cannot pay. The SDK owns no wallet, so it prints what to fund.
//! `examples/simple/submarine.rs` is the same swap through `KaleidoSwap`.
//!
//! ```text
//! KALEIDO_SWAP_MNEMONIC="…12 words…" BOLT11_INVOICE="lntbs…" \
//!   REFUND_ADDRESS="tb1…" cargo run --example advanced_submarine
//! ```

mod common;

use anyhow::{Context, Result};
use kaleidoswap::boltz::CreateSubmarineRequest;
use kaleidoswap::fees::Fee;
use kaleidoswap::network::{BitcoinChain, Chain};
use kaleidoswap::swaps::{
    ChainClient, CreatePins, SwapScript, SwapTransactionParams, TransactionOptions,
};
use kaleidoswap::PublicKey;

use common::{
    api_client, bitcoin_address, bitcoin_esplora, network, required_env, save_swap, sdk, swap_key,
    wait_for_any,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let network = network()?;
    let bitcoin = Chain::Bitcoin(BitcoinChain::from(network));
    let api = api_client(network)?;
    let invoice = required_env("BOLT11_INVOICE")?;
    let refund_address = bitcoin_address("REFUND_ADDRESS", network)?;
    let (swap_index, refund_key) = swap_key(network)?;
    let refund_public_key = PublicKey::new(refund_key.public_key());

    // Passing the card's hash back is what holds the maker to these terms.
    let pairs = sdk(api.get_submarine_pairs().await, "fetch submarine pairs")?;
    let card = pairs
        .get("BTC", "BTC")
        .context("the maker does not advertise the BTC -> BTC submarine pair")?;

    // Returns only a response that matches the invoice, the card and our own
    // refund key: a lockup we could not refund fails here, before funding.
    let response = sdk(
        api.create_submarine_swap(
            &CreateSubmarineRequest {
                from: "BTC".to_owned(),
                to: "BTC".to_owned(),
                invoice,
                refund_public_key,
                pair_hash: Some(card.hash.clone()),
                referral_id: None,
                webhook: None,
            },
            bitcoin,
            bitcoin,
            &CreatePins::default(),
        )
        .await,
        "create the submarine swap",
    )?;
    let saved = save_swap(network, swap_index, &response.id, &response)?;

    println!("swap id:    {}", response.id);
    println!("swap index: {swap_index}  (never reuse it)");
    println!("saved to:   {}", saved.display());
    println!(
        "\nFund exactly {} sat to:\n  {}\n",
        response.expected_amount, response.address
    );
    if !response.accept_zero_conf {
        println!("The maker waits for a confirmation before paying the invoice.");
    }

    let outcome = wait_for_any(
        &api,
        &response.id,
        &[
            "transaction.claimed",
            "invoice.failedToPay",
            "transaction.lockupFailed",
            "swap.expired",
        ],
    )
    .await?;
    if outcome == "transaction.claimed" {
        println!("\nDone: the invoice was paid and the lockup claimed.");
        return Ok(());
    }

    // The maker could not pay: take the lockup back. Cooperative first, the
    // maker co-signing so there is no timelock to wait out.
    println!("\n{outcome}: refunding the lockup to {refund_address}");
    let chain_client = ChainClient::new().with_bitcoin(bitcoin_esplora(network));
    let script = sdk(
        SwapScript::submarine_from_swap_resp(bitcoin, &response, refund_public_key),
        "rebuild the submarine script",
    )?;
    let params = |cooperative: bool| {
        let mut options = TransactionOptions::default().with_cooperative(cooperative);
        if let Some(auth) = response.swap_auth.clone() {
            options = options.with_swap_auth(auth);
        }
        SwapTransactionParams {
            keys: refund_key,
            output_address: refund_address.clone(),
            fee: Fee::Relative(2.0),
            swap_id: response.id.clone(),
            chain_client: &chain_client,
            boltz_api: &api,
            options: Some(options),
        }
    };
    let refund = match script.construct_refund(params(true)).await {
        Ok(refund) => refund,
        // The script path needs nothing from the maker, but opens only at the
        // lockup's timeout. Until then the broadcast is refused.
        Err(error) => {
            println!("cooperative refund unavailable ({error}); refunding by script path");
            sdk(
                script.construct_refund(params(false)).await,
                "build the refund",
            )?
        }
    };
    let txid = sdk(chain_client.broadcast_tx(&refund).await, "broadcast refund")?;
    println!("\nrefund broadcast: {txid}");
    Ok(())
}
