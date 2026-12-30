//! What the maker will trade right now, and on what terms. No keys, no funds,
//! no configuration: run it first.
//!
//! ```text
//! cargo run --example pairs
//! ```

mod common;

use anyhow::Result;

use common::{api_client, network, sdk};

/// One printable row per advertised route.
struct Row {
    from: String,
    to: String,
    minimal: u64,
    maximal: u64,
    percentage: f64,
    miner_fee: u64,
    hash: String,
}

fn print(title: &str, rows: Vec<Row>) {
    println!("\n{title}");
    if rows.is_empty() {
        println!("  (none advertised)");
    }
    for row in rows {
        // Base units of the asset you send: sats for BTC and L-BTC, not L-USDT.
        let unit = match row.from.as_str() {
            "BTC" | "L-BTC" => "sat".to_owned(),
            other => format!("{other} units"),
        };
        println!(
            "  {:<16} {}-{} {unit}  fee {}% + {}  hash {}…",
            format!("{} -> {}", row.from, row.to),
            row.minimal,
            row.maximal,
            row.percentage,
            row.miner_fee,
            row.hash.chars().take(12).collect::<String>(),
        );
    }
}

/// Flattens a `from -> to -> card` catalogue into rows. The three cards have
/// the same fields but different types.
macro_rules! rows {
    ($pairs:expr, |$fees:ident| $miner_fee:expr) => {
        $pairs
            .iter()
            .flat_map(|(from, tos)| tos.iter().map(move |(to, card)| (from, to, card)))
            .map(|(from, to, card)| {
                let $fees = &card.fees;
                Row {
                    from: from.clone(),
                    to: to.clone(),
                    minimal: card.limits.minimal,
                    maximal: card.limits.maximal,
                    percentage: card.fees.percentage,
                    miner_fee: $miner_fee,
                    hash: card.hash.clone(),
                }
            })
            .collect()
    };
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let api = api_client(network()?)?;
    let submarine = sdk(api.get_submarine_pairs().await, "fetch submarine pairs")?;
    let reverse = sdk(api.get_reverse_pairs().await, "fetch reverse pairs")?;
    let chain = sdk(api.get_chain_pairs().await, "fetch chain pairs")?;

    print(
        "SUBMARINE  (you send the first leg, the maker pays a Lightning invoice)",
        rows!(submarine.pairs, |fees| fees.network()),
    );
    print(
        "REVERSE    (you pay a Lightning invoice, the maker sends the second leg)",
        rows!(reverse.pairs, |fees| fees.lockup() + fees.claim_estimate()),
    );
    print(
        "CHAIN      (you send the first leg on chain, the maker sends the second)",
        rows!(chain.pairs, |fees| fees.server()
            + fees.lockup()
            + fees.claim_estimate()),
    );
    println!("\nARKD is quoted over the Intents corridor, not here: see corridor.rs.");
    Ok(())
}
