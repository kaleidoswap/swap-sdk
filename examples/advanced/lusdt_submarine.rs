//! L-USDT on Liquid -> BTC Lightning submarine swap.
//!
//! The same steps as `submarine.rs`, with the asset pinned: `LUSDT_ASSET_ID`
//! says which asset is L-USDT, and the maker's pair card is only cross-checked
//! against it.
//!
//! ```text
//! KALEIDO_SWAP_MNEMONIC="…12 words…" LUSDT_ASSET_ID="<asset id>" \
//!   BOLT11_INVOICE="lntbs…" cargo run --example lusdt_submarine
//! ```

mod common;

use anyhow::{Context, Result};
use kaleidoswap::boltz::CreateSubmarineRequest;
use kaleidoswap::network::{BitcoinChain, Chain, LiquidChain};
use kaleidoswap::swaps::CreatePins;
use kaleidoswap::PublicKey;

use common::{api_client, network, required_env, save_swap, sdk, swap_key, wait_for_status};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let network = network()?;
    let api = api_client(network)?;
    let invoice = required_env("BOLT11_INVOICE")?;
    let (swap_index, refund_key) = swap_key(network)?;

    // Passing the card's hash back is what holds the maker to these terms.
    let pairs = sdk(api.get_submarine_pairs().await, "fetch submarine pairs")?;
    let card = pairs
        .get_lusdt_to_btc_pair()
        .context("the maker does not advertise the L-USDT -> BTC submarine pair")?;

    // Returns only a response that matches the invoice, the card, our refund
    // key and the pinned asset. The maker does not get to say which asset is
    // L-USDT.
    let response = sdk(
        api.create_submarine_swap(
            &CreateSubmarineRequest {
                from: "L-USDT".to_owned(),
                to: "BTC".to_owned(),
                invoice,
                refund_public_key: PublicKey::new(refund_key.public_key()),
                pair_hash: Some(card.hash),
                referral_id: None,
                webhook: None,
            },
            Chain::Liquid(LiquidChain::from(network)),
            Chain::Bitcoin(BitcoinChain::from(network)),
            &CreatePins {
                lusdt_asset_id: Some(required_env("LUSDT_ASSET_ID")?),
                ..Default::default()
            },
        )
        .await,
        "create the L-USDT submarine swap",
    )?;
    let saved = save_swap(network, swap_index, &response.id, &response)?;

    println!("swap id:        {}", response.id);
    println!("swap index:     {swap_index}  (never reuse it)");
    println!("saved to:       {}", saved.display());
    println!(
        "L-USDT asset:   {}",
        response
            .asset_id
            .as_deref()
            .context("response omits assetId")?
    );
    println!(
        "L-BTC fee asset: {}",
        response
            .fee_asset_id
            .as_deref()
            .context("response omits feeAssetId")?
    );
    println!(
        "\nFund exactly {} units of that L-USDT asset to:\n  {}\n",
        response.expected_amount, response.address
    );
    println!("Your Liquid wallet pays the funding transaction's fee in L-BTC.");

    // If the maker cannot pay, the same key refunds the lockup after its
    // timeout through `SwapScript::prepare_liquid_refund`.
    wait_for_status(&api, &response.id, "transaction.claimed").await?;
    println!("\nDone: the invoice was paid and the lockup claimed.");
    Ok(())
}
