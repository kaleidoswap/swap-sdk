//! A Lightning payment -> L-USDT on Liquid.
//!
//! The same steps as `reverse.rs`, with two differences: `LUSDT_ASSET_ID` pins
//! the asset, and the claim's fee is paid in L-BTC, which the L-USDT lockup
//! does not hold. The SDK writes a PSET template, your Liquid wallet funds it,
//! and the SDK checks the result and signs the swap input. `examples/README.md`
//! describes the two files.
//!
//! ```text
//! KALEIDO_SWAP_MNEMONIC="…12 words…" LUSDT_ASSET_ID="<asset id>" \
//!   LUSDT_CLAIM_ADDRESS="tlq1…" cargo run --example lusdt_reverse
//! ```

mod common;

use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use kaleidoswap::boltz::CreateReverseRequest;
use kaleidoswap::network::{BitcoinChain, Chain, LiquidChain, LiquidClient};
use kaleidoswap::swaps::{
    BtcLikeTransaction, ChainClient, CreatePins, FundedLiquidPset, LiquidPsetParams, SwapScript,
};
use kaleidoswap::util::secrets::Preimage;
use kaleidoswap::PublicKey;

use common::{
    api_client, liquid_address, liquid_esplora, network, optional_env, optional_u64, required_env,
    save_swap, sdk, swap_key, wait_for_file, wait_for_status,
};

/// Blocks the lockup must have left before its timeout when we pay.
const MIN_TIMEOUT_HEADROOM_BLOCKS: u32 = 120;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let network = network()?;
    let liquid = Chain::Liquid(LiquidChain::from(network));
    let api = api_client(network)?;
    let amount = optional_u64("INVOICE_AMOUNT_SATS", 50_000)?;
    let claim_address = liquid_address("LUSDT_CLAIM_ADDRESS", network)?;
    let template_path = PathBuf::from(optional_env(
        "LUSDT_PSET_TEMPLATE",
        "lusdt-reverse-claim-template.json",
    ));
    let funded_path = PathBuf::from(optional_env(
        "LUSDT_FUNDED_PSET",
        "lusdt-reverse-funded-pset.json",
    ));
    if funded_path.exists() {
        bail!(
            "{} already exists; remove the stale wallet response before starting",
            funded_path.display()
        );
    }
    let (swap_index, claim_key) = swap_key(network)?;
    let claim_public_key = PublicKey::new(claim_key.public_key());
    let preimage = Preimage::from_swap_key(&claim_key);

    // Passing the card's hash back is what holds the maker to these terms.
    let pairs = sdk(api.get_reverse_pairs().await, "fetch reverse pairs")?;
    let card = pairs
        .get_btc_to_lusdt_pair()
        .context("the maker does not advertise the BTC -> L-USDT reverse pair")?;
    sdk(
        card.limits.within(amount),
        "check the amount against the pair limits",
    )?;

    // Returns only a response whose invoice carries our amount and payment
    // hash, and whose lockup holds the pinned asset for our key. The maker does
    // not get to say which asset is L-USDT.
    let response = sdk(
        api.create_reverse_swap(
            &CreateReverseRequest {
                from: "BTC".to_owned(),
                to: "L-USDT".to_owned(),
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
            Chain::Bitcoin(BitcoinChain::from(network)),
            liquid,
            &CreatePins {
                lusdt_asset_id: Some(required_env("LUSDT_ASSET_ID")?),
                ..Default::default()
            },
        )
        .await,
        "create the L-USDT reverse swap",
    )?;

    // Our own chain tip, never the maker's: a nearly mature lockup is not one
    // to pay.
    let esplora = liquid_esplora(network);
    let tip = sdk(esplora.get_tip_height().await, "read the Liquid tip")?;
    sdk(
        response.validate_timeout_headroom(tip, MIN_TIMEOUT_HEADROOM_BLOCKS),
        "check the lockup timeout",
    )?;
    let script = sdk(
        SwapScript::reverse_from_swap_resp(liquid, &response, claim_public_key),
        "rebuild the reverse script",
    )?;
    let invoice = response
        .invoice
        .as_deref()
        .context("the reverse response carries no invoice")?;
    let saved = save_swap(network, swap_index, &response.id, &response)?;

    println!("swap id:    {}", response.id);
    println!("swap index: {swap_index}  (never reuse it)");
    println!("saved to:   {}", saved.display());
    println!("payout:     {} L-USDT units", response.onchain_amount);
    println!("\nPay this invoice ({amount} sat):\n\n{invoice}\n");
    println!("Waiting for the maker's Liquid lockup to confirm.");
    wait_for_status(&api, &response.id, "transaction.confirmed").await?;

    let chain_client = ChainClient::new().with_liquid(esplora);
    let quoted_fee_cap = card.fees.claim_estimate();
    let max_fee = optional_u64("MAX_CLAIM_FEE_SATS", quoted_fee_cap)?;
    let prepared = sdk(
        script
            .prepare_liquid_claim(LiquidPsetParams {
                output_address: claim_address,
                max_fee,
                quoted_fee_cap,
                swap_id: response.id.clone(),
                chain_client: &chain_client,
                boltz_api: &api,
                options: None,
            })
            .await,
        "prepare caller-funded L-USDT claim",
    )?;
    fs::write(
        &template_path,
        serde_json::to_vec_pretty(&prepared.template())?,
    )
    .with_context(|| format!("write {}", template_path.display()))?;
    println!(
        "wallet request written to {}; waiting for {}",
        template_path.display(),
        funded_path.display()
    );

    // The wallet adds an L-BTC fee input, optional L-BTC change, and an
    // explicit fee output; blinds outputs when needed; signs only its inputs;
    // and returns the funded PSET plus the payout output's unblinded secrets.
    wait_for_file(&funded_path).await?;
    let funded: FundedLiquidPset = serde_json::from_slice(
        &fs::read(&funded_path).with_context(|| format!("read {}", funded_path.display()))?,
    )
    .with_context(|| format!("decode {}", funded_path.display()))?;
    let claim = sdk(
        prepared.finalize_claim(funded, &claim_key, &preimage).await,
        "validate and finalize L-USDT claim",
    )?;
    let txid = sdk(
        chain_client
            .broadcast_tx(&BtcLikeTransaction::liquid(claim))
            .await,
        "broadcast L-USDT claim",
    )?;
    println!("\nclaim broadcast: {txid}");

    wait_for_status(&api, &response.id, "invoice.settled").await?;
    println!("\nDone: the L-USDT was claimed to your wallet.");
    Ok(())
}
