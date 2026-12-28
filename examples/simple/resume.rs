//! Pick up every swap the store still holds: claim what is claimable, refund
//! what is refundable, then follow the rest to the end. Run it after a crash,
//! or at startup before anything else.
//!
//! ```text
//! KALEIDO_SWAP_MNEMONIC="…12 words…" cargo run --example simple_resume
//! ```

// `FileStore` keeps the swaps on disk, so this is a native program. The wasm
// build only compiles it, as `cargo test` does for every example.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use {
    anyhow::{bail, Context, Result},
    kaleidoswap::kaleidoswap::{FileStore, KaleidoSwap, KaleidoSwapOptions, MnemonicSigner},
    kaleidoswap::network::Network,
    std::{env, path::PathBuf, sync::Arc},
};

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn main() {}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let network = Network::Signet;
    let mnemonic =
        env::var("KALEIDO_SWAP_MNEMONIC").context("KALEIDO_SWAP_MNEMONIC must be set")?;

    let store = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/swaps/simple");
    let kaleido = KaleidoSwap::new(KaleidoSwapOptions {
        network,
        store: Arc::new(FileStore::new(store)),
        signer: Arc::new(MnemonicSigner::from_swap_mnemonic(
            &mnemonic, None, network,
        )?),
        maker_url: None,
        api_key: None,
        bitcoin_esplora_url: None,
        liquid_esplora_url: None,
        poll_interval: None,
        fee_sat_per_vb: None,
        fee_policy: None,
        quote_ttl: None,
        maker_timeout: None,
        reverse_timeout_headroom: None,
    })?;

    let report = kaleido.resume().await?;
    for record in &report.settled {
        println!("{}: settled", record.id);
    }
    for record in &report.refunded {
        println!("{}: refunded", record.id);
    }
    let mut problems = report.failed.len() + report.errors.len();
    for record in &report.failed {
        eprintln!("{}: failed", record.id);
    }
    for failure in &report.errors {
        eprintln!("{}: {}", failure.id, failure.error);
    }

    // A swap still in flight moves only while something watches it.
    for swap in &report.resumed {
        match swap
            .watch(|phase| println!("{}: {}", swap.id(), phase.as_str()))
            .await
        {
            Ok(_) => println!("{}: settled", swap.id()),
            Err(error) => {
                problems += 1;
                eprintln!("{}: {error}", swap.id());
            }
        }
    }

    if problems > 0 {
        bail!("{problems} swap(s) did not settle or refund");
    }
    Ok(())
}
