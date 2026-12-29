//! Chain swap with the engine: on-chain BTC -> L-BTC on Liquid.
//!
//! You lock bitcoin, the maker locks L-BTC against the same preimage, and we
//! claim it; if the maker never does, we refund the bitcoin. The two legs have
//! independent keys, so one swap takes two swap indexes: `KALEIDO_SWAP_INDEX`
//! claims and the next one refunds. The SDK owns no wallet, so it prints what
//! to fund.
//!
//! ```text
//! KALEIDO_SWAP_MNEMONIC="…12 words…" LIQUID_CLAIM_ADDRESS="tlq1…" \
//!   REFUND_ADDRESS="tb1…" cargo run --example chain
//! ```

mod common;

use anyhow::{Context, Result};
use kaleidoswap::boltz::{CreateChainRequest, Side};
use kaleidoswap::fees::Fee;
use kaleidoswap::network::{BitcoinChain, BitcoinClient, Chain, LiquidChain, LiquidClient};
use kaleidoswap::swaps::{
    ChainClient, CreatePins, SwapScript, SwapTransactionParams, TransactionOptions,
};
use kaleidoswap::util::secrets::Preimage;
use kaleidoswap::PublicKey;

use common::{
    api_client, bitcoin_address, bitcoin_esplora, liquid_address, liquid_esplora, network,
    optional_u64, save_swap, sdk, swap_key, swap_key_at, wait_for_any, wait_for_status,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let network = network()?;
    let bitcoin = Chain::Bitcoin(BitcoinChain::from(network));
    let liquid = Chain::Liquid(LiquidChain::from(network));
    let api = api_client(network)?;
    let amount = optional_u64("LOCKUP_AMOUNT_SATS", 50_000)?;
    let claim_address = liquid_address("LIQUID_CLAIM_ADDRESS", network)?;
    let refund_address = bitcoin_address("REFUND_ADDRESS", network)?;
    let (swap_index, claim_key) = swap_key(network)?;
    let refund_key = swap_key_at(network, swap_index + 1)?;
    let claim_public_key = PublicKey::new(claim_key.public_key());
    let refund_public_key = PublicKey::new(refund_key.public_key());
    let preimage = Preimage::from_swap_key(&claim_key);

    // Passing the card's hash back is what holds the maker to these terms.
    let pairs = sdk(api.get_chain_pairs().await, "fetch chain pairs")?;
    let card = pairs
        .get("BTC", "L-BTC")
        .context("the maker does not advertise the BTC -> L-BTC chain pair")?;
    sdk(
        card.limits.within(amount),
        "check the amount against the pair limits",
    )?;

    // Returns only a response whose lockup we can refund and whose other leg
    // we can claim, for the amounts the card gives.
    let response = sdk(
        api.create_chain_swap(
            &CreateChainRequest {
                from: "BTC".to_owned(),
                to: "L-BTC".to_owned(),
                preimage_hash: preimage.sha256,
                claim_public_key: Some(claim_public_key),
                refund_public_key: Some(refund_public_key),
                user_lock_amount: Some(amount),
                server_lock_amount: None,
                pair_hash: Some(card.hash.clone()),
                referral_id: None,
                webhook: None,
                claim_fee_output: None,
            },
            bitcoin,
            liquid,
            &CreatePins::default(),
        )
        .await,
        "create the chain swap",
    )?;

    // Our own chain tips, never the maker's: the L-BTC leg must leave time to
    // claim, and our refund must open only after it.
    let bitcoin_client = bitcoin_esplora(network);
    let liquid_client = liquid_esplora(network);
    let bitcoin_tip = sdk(
        bitcoin_client.get_tip_height().await,
        "read the Bitcoin tip",
    )?;
    let liquid_tip = sdk(liquid_client.get_tip_height().await, "read the Liquid tip")?;
    sdk(
        response.validate_timeouts(bitcoin, bitcoin_tip, liquid, liquid_tip),
        "check both timeouts",
    )?;
    let saved = save_swap(network, swap_index, &response.id, &response)?;

    println!("swap id:      {}", response.id);
    println!(
        "swap indexes: {swap_index} and {}  (never reuse either)",
        swap_index + 1
    );
    println!("saved to:     {}", saved.display());
    println!(
        "\nFund exactly {} sat to:\n  {}\n",
        response.lockup_details.amount, response.lockup_details.lockup_address
    );
    println!("Waiting for the maker to lock the L-BTC.");

    let lockup_script = sdk(
        SwapScript::chain_from_swap_resp(
            bitcoin,
            Side::Lockup,
            response.lockup_details.clone(),
            refund_public_key,
        ),
        "rebuild the lockup script",
    )?;
    let chain_client = ChainClient::new()
        .with_bitcoin(bitcoin_client)
        .with_liquid(liquid_client);
    let options = |cooperative: bool| {
        let options = TransactionOptions::default().with_cooperative(cooperative);
        match response.swap_auth.clone() {
            Some(auth) => options.with_swap_auth(auth),
            None => options,
        }
    };

    let outcome = wait_for_any(
        &api,
        &response.id,
        &[
            "transaction.server.confirmed",
            "transaction.lockupFailed",
            "transaction.failed",
            "transaction.refunded",
            "swap.expired",
        ],
    )
    .await?;
    if outcome != "transaction.server.confirmed" {
        // Cooperative first; the script path opens at the lockup's timeout.
        println!("\n{outcome}: refunding the lockup to {refund_address}");
        let params = |cooperative: bool| SwapTransactionParams {
            keys: refund_key,
            output_address: refund_address.clone(),
            fee: Fee::Relative(2.0),
            swap_id: response.id.clone(),
            chain_client: &chain_client,
            boltz_api: &api,
            options: Some(options(cooperative)),
        };
        let refund = match lockup_script.construct_refund(params(true)).await {
            Ok(refund) => refund,
            Err(error) => {
                println!("cooperative refund unavailable ({error}); refunding by script path");
                sdk(
                    lockup_script.construct_refund(params(false)).await,
                    "build the refund",
                )?
            }
        };
        let txid = sdk(chain_client.broadcast_tx(&refund).await, "broadcast refund")?;
        println!("\nrefund broadcast: {txid}");
        return Ok(());
    }

    // The claim reveals the preimage, so `construct_claim` checks the maker's
    // lockup on our own chain client first. A cooperative claim also signs the
    // maker's claim of our lockup, which is why it takes the refund key.
    let claim_script = sdk(
        SwapScript::chain_from_swap_resp(
            liquid,
            Side::Claim,
            response.claim_details.clone(),
            claim_public_key,
        ),
        "rebuild the claim script",
    )?;
    let params = |options: TransactionOptions| SwapTransactionParams {
        keys: claim_key,
        output_address: claim_address.clone(),
        fee: Fee::Relative(0.1),
        swap_id: response.id.clone(),
        chain_client: &chain_client,
        boltz_api: &api,
        options: Some(options),
    };
    let cooperative = options(true).with_chain_claim(refund_key, lockup_script);
    let claim = match claim_script
        .construct_claim(&preimage, params(cooperative))
        .await
    {
        Ok(tx) => tx,
        Err(error) => {
            println!("cooperative claim unavailable ({error}); claiming by script path");
            sdk(
                claim_script
                    .construct_claim(&preimage, params(options(false)))
                    .await,
                "build the claim",
            )?
        }
    };
    let txid = sdk(chain_client.broadcast_tx(&claim).await, "broadcast claim")?;
    println!("\nclaim broadcast: {txid}");

    wait_for_status(&api, &response.id, "transaction.claimed").await?;
    println!(
        "\nDone: {} sat of L-BTC claimed to {claim_address}",
        response.claim_details.amount
    );
    Ok(())
}
