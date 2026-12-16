//! Support shared by the engine-level examples. Each example compiles its own
//! copy and calls only part of it.
#![allow(dead_code)]

use std::env;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use kaleidoswap::boltz::BoltzApiClientV2;
use kaleidoswap::error::Error as SdkError;
use kaleidoswap::network::{LiquidChain, Network};
use kaleidoswap::util::secrets::SwapMasterKey;
use kaleidoswap::Keypair;

/// Writes `bytes` readable by the owner only. The state files the examples
/// keep carry the swap's `swap_auth`, which is issued once and authorizes the
/// maker's calls for that swap.
pub fn write_secret(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut file| file.write_all(bytes))
        .with_context(|| format!("write {}", path.display()))
}

pub fn sdk<T>(result: std::result::Result<T, SdkError>, operation: &str) -> Result<T> {
    result.map_err(|error| anyhow!("{operation}: {error}"))
}

pub fn required_env(name: &str) -> Result<String> {
    env::var(name).with_context(|| format!("{name} must be set"))
}

pub fn optional_env(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_owned())
}

pub fn optional_u64(name: &str, default: u64) -> Result<u64> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .with_context(|| format!("{name} must be an unsigned integer")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error).with_context(|| format!("read {name}")),
    }
}

pub fn network() -> Result<(Network, LiquidChain)> {
    match optional_env("KALEIDO_NETWORK", "regtest")
        .to_ascii_lowercase()
        .as_str()
    {
        "mainnet" => Ok((Network::Mainnet, LiquidChain::Liquid)),
        "testnet" => Ok((Network::Testnet, LiquidChain::LiquidTestnet)),
        // The KaleidoSwap maker's network. Liquid has no signet, so the L-BTC
        // side is Liquid testnet — see `From<Network> for LiquidChain`.
        "signet" => Ok((Network::Signet, LiquidChain::LiquidTestnet)),
        "regtest" => Ok((Network::Regtest, LiquidChain::LiquidRegtest)),
        other => {
            bail!("unsupported KALEIDO_NETWORK '{other}'; use mainnet, testnet, signet, or regtest")
        }
    }
}

pub fn api_client() -> Result<BoltzApiClientV2> {
    let url = optional_env("KALEIDO_MAKER_URL", "http://localhost:9001/v2");
    sdk(
        BoltzApiClientV2::new(
            url.trim_end_matches('/').to_owned(),
            Some(Duration::from_secs(30)),
        ),
        "build maker client",
    )
}

pub fn swap_key(network: Network) -> Result<(u64, Keypair)> {
    let mnemonic = required_env("KALEIDO_SWAP_MNEMONIC")?;
    let index = optional_u64("KALEIDO_SWAP_INDEX", 0)?;
    let master = sdk(
        SwapMasterKey::from_mnemonic(&mnemonic, None, network),
        "load swap mnemonic",
    )?;
    let key = sdk(master.derive_swapkey(index), "derive per-swap key")?;
    Ok((index, key))
}

pub async fn wait_for_status(api: &BoltzApiClientV2, swap_id: &str, target: &str) -> Result<()> {
    let timeout = Duration::from_secs(optional_u64("KALEIDO_WAIT_TIMEOUT_SECS", 3_600)?);
    let deadline = Instant::now() + timeout;
    let mut previous = String::new();

    loop {
        let response = sdk(api.get_swap(swap_id).await, "query swap status")?;
        if response.status != previous {
            println!("status: {}", response.status);
            previous.clone_from(&response.status);
        }
        if response.status == target {
            return Ok(());
        }
        if is_failure_status(&response.status) {
            bail!("swap entered terminal failure status {}", response.status);
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for {target}; last status was {previous}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn wait_for_file(path: &Path) -> Result<()> {
    let timeout = Duration::from_secs(optional_u64("KALEIDO_WAIT_TIMEOUT_SECS", 3_600)?);
    let deadline = Instant::now() + timeout;
    while !path.is_file() {
        if Instant::now() >= deadline {
            bail!("timed out waiting for wallet response {}", path.display());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Ok(())
}

/// Polls until the swap reaches one of `targets` and returns it, printing each
/// status change. Unlike [`wait_for_status`], a failure status is an answer
/// here: a submarine swap that cannot be paid is one to refund.
pub async fn wait_for_any(
    api: &BoltzApiClientV2,
    swap_id: &str,
    targets: &[&str],
) -> Result<String> {
    let timeout = Duration::from_secs(optional_u64("KALEIDO_WAIT_TIMEOUT_SECS", 3_600)?);
    let deadline = Instant::now() + timeout;
    let mut previous = String::new();
    loop {
        let response = sdk(api.get_swap(swap_id).await, "query swap status")?;
        if response.status != previous {
            println!("status: {}", response.status);
            previous.clone_from(&response.status);
        }
        if targets.contains(&response.status.as_str()) {
            return Ok(response.status);
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for one of {targets:?}; last status was {previous}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The union of the terminal non-success states of `SubSwapStates` and
/// `RevSwapStates`. Both directions share this helper, and a state that is
/// unreachable for one of them is simply never observed. Missing any of these
/// would leave the caller polling until `KALEIDO_WAIT_TIMEOUT_SECS` instead of
/// reporting the outcome.
fn is_failure_status(status: &str) -> bool {
    matches!(
        status,
        // Both directions: the swap window closed.
        "swap.expired"
            // Submarine: the user underpaid the lockup, or the Maker could not
            // pay the invoice and the lockup now needs a timeout refund.
            | "transaction.lockupFailed"
            | "invoice.failedToPay"
            // Reverse: the hold invoice was cancelled before it was paid, the
            // Maker could not lock up, or it reclaimed its own lockup because
            // the claim never landed.
            | "invoice.expired"
            | "transaction.failed"
            | "transaction.refunded"
    )
}
