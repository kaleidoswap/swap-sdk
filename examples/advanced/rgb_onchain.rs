//! On-chain BTC <-> USDT-RGB swap in one transaction: no HTLC and no refund.
//! The SDK quotes, verifies and tracks; the two signing steps belong to an
//! rgb-lib wallet, so this example hands them over in files:
//!
//! ```text
//! cargo run --example rgb_onchain
//!   Quote and verify. Writes the offer to $RGB_ONCHAIN_DIR/offer.json and
//!   stops. Feed it to the wallet's accept_swap_offer; save the request.
//!
//! RGB_ONCHAIN_SWAP_ID=... cargo run --example rgb_onchain request
//!   Posts request.json, writes proposal.json. Needs the wallet's
//!   list_unspents output in unspents.json: a proposal that lists any of those
//!   coins as the maker's is refused. Feed proposal.json to
//!   complete_swap_proposal; save the completion.
//!
//! RGB_ONCHAIN_SWAP_ID=... cargo run --example rgb_onchain complete
//!   Posts completion.json; the maker signs last and broadcasts. Writes
//!   finalized.json for accept_swap_transfers, then tracks the swap to a
//!   terminal state.
//! ```
//!
//! The live signet maker ships these pairs disabled; run it against a regtest
//! maker with `KALEIDO_NETWORK=regtest`.

mod common;

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use kaleidoswap::network::Network;
use kaleidoswap::rgb::onchain::{
    RgbOnchainAmountDirection, RgbOnchainOutpoint, RgbOnchainQuoteExpectations,
    RgbOnchainQuoteRequest, RGB_ONCHAIN_BTC_TO_USDT_RGB,
};
use serde_json::Value;

use common::{api_client, network, optional_env, optional_u64, required_env, sdk};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let network = network()?;
    let api = api_client(network)?;
    let dir = PathBuf::from(optional_env("RGB_ONCHAIN_DIR", "rgb-onchain-swap"));
    fs::create_dir_all(&dir)?;
    let read = |name: &str| -> Result<Value> {
        let path = dir.join(name);
        let text = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&text).with_context(|| format!("decode {}", path.display()))
    };
    let write = |name: &str, message: &Value| -> Result<()> {
        let path = dir.join(name);
        fs::write(&path, message.to_string()).with_context(|| format!("write {}", path.display()))
    };

    match std::env::args().nth(1).as_deref().unwrap_or("quote") {
        "quote" => {
            let pair = optional_env("RGB_ONCHAIN_PAIR", RGB_ONCHAIN_BTC_TO_USDT_RGB);
            let (from, to) = pair
                .split_once('/')
                .context("RGB_ONCHAIN_PAIR must be FROM/TO")?;
            let pairs = sdk(api.rgb_onchain_pairs().await, "fetch the pairs")?;
            let card = pairs
                .get(from, to)
                .with_context(|| format!("the maker does not serve {pair}"))?;
            println!(
                "{pair}: rate {}, {}% fee, limits {}..{}",
                card.rate, card.fees.percentage, card.limits.minimal, card.limits.maximal
            );

            let request = RgbOnchainQuoteRequest {
                pair,
                amount: optional_u64("RGB_ONCHAIN_AMOUNT", 100_000)?,
                direction: RgbOnchainAmountDirection::From,
            };
            // rgb-lib's network name for the wallet; check yours for signet.
            let rgb_network = match network {
                Network::Regtest => "Regtest",
                _ => "Signet",
            };
            let expect = RgbOnchainQuoteExpectations {
                asset_id: required_env("USDT_RGB_ASSET_ID")?,
                bitcoin_network: optional_env("RGB_BITCOIN_NETWORK", rgb_network),
                max_network_fee_sat: Some(optional_u64("RGB_ONCHAIN_MAX_FEE_SAT", 10_000)?),
                // The price protection: the least you accept to receive, in the
                // output asset's base units (sats, or USDT-RGB's 6-decimal
                // units). max_service_fee alone would not bound it.
                min_to_amount: Some(
                    required_env("RGB_ONCHAIN_MIN_TO_AMOUNT")?
                        .parse()
                        .context("RGB_ONCHAIN_MIN_TO_AMOUNT must be an unsigned integer")?,
                ),
                max_offer_ttl_secs: Some(3_600),
                // Sats each RGB output carries; rgb-lib's default is 1,000.
                max_rgb_output_sat: Some(2_000),
                ..Default::default()
            };
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            // An error unless the quote, and the offer in it, are what we asked.
            let quote = sdk(
                api.rgb_onchain_quote(&request, &expect, now).await,
                "quote the swap",
            )?;
            write("offer.json", &quote.offer)?;
            println!("quote {}", quote.id);
            println!("  you send:    {}", quote.from_amount);
            println!(
                "  you receive: {} (fee {})",
                quote.to_amount, quote.service_fee
            );
            println!("  miner fee:   {} sat, on top", quote.network_fee_sat);
            println!("  request by:  {} (unix seconds)", quote.expires_at);
            println!(
                "\noffer written to {}. Run accept_swap_offer, save request.json beside it, \
                 then:\n  RGB_ONCHAIN_SWAP_ID={} cargo run --example rgb_onchain request",
                dir.join("offer.json").display(),
                quote.id
            );
        }
        "request" => {
            let id = required_env("RGB_ONCHAIN_SWAP_ID")?;
            // Every coin the wallet holds: rgb-lib's list_unspents. rgb-lib
            // before kaleidoswap/rgb-lib#18 signs any of them a proposal lists,
            // so the SDK refuses a proposal that lists one as the maker's.
            let unspents = read("unspents.json")?;
            let wallet = unspents
                .as_array()
                .context("unspents.json must be a list")?
                .iter()
                .map(|unspent| {
                    serde_json::from_value(unspent["utxo"]["outpoint"].clone())
                        .context("unspents.json entry without utxo.outpoint")
                })
                .collect::<Result<Vec<RgbOnchainOutpoint>>>()?;
            let answer = sdk(
                api.rgb_onchain_request(&id, &read("request.json")?, &wallet)
                    .await,
                "request the proposal",
            )?;
            write("proposal.json", &answer.proposal)?;
            println!("maker inputs (none of them yours):");
            for outpoint in &answer.maker_inputs {
                println!("  {outpoint}");
            }
            println!(
                "{id}: {}. Run complete_swap_proposal on proposal.json, save completion.json, \
                 then: cargo run --example rgb_onchain complete",
                answer.status
            );
        }
        "complete" => {
            let id = required_env("RGB_ONCHAIN_SWAP_ID")?;
            let done = sdk(
                api.rgb_onchain_complete(&id, &read("completion.json")?)
                    .await,
                "complete the swap",
            )?;
            write("finalized.json", &done.completion)?;
            println!("{id}: broadcast {}", done.txid);
            let last = loop {
                let swap = sdk(api.rgb_onchain_swap(&id).await, "read the swap")?;
                println!("  {:?} ({} confirmations)", swap.status, swap.confirmations);
                if swap.status.is_terminal() {
                    break swap.status;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            };
            if !last.is_settled() {
                bail!("swap {id} ended {last:?}, not settled");
            }
            println!("Done. Run accept_swap_transfers with finalized.json.");
        }
        step => bail!("unknown step {step}: quote | request | complete"),
    }
    Ok(())
}
