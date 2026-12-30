//! Support shared by the engine-level examples. Each example compiles its own
//! copy and calls only part of it.
#![allow(dead_code)]

use std::env;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use kaleidoswap::boltz::{BoltzApiClientV2, BOLTZ_REGTEST, KALEIDOSWAP_SIGNET_URL_V2};
use kaleidoswap::error::Error as SdkError;
use kaleidoswap::network::esplora::{EsploraBitcoinClient, EsploraLiquidClient};
use kaleidoswap::network::{BitcoinChain, LiquidChain, Network};
use kaleidoswap::util::secrets::SwapMasterKey;
use kaleidoswap::Keypair;

/// Writes a create response to `examples/swaps/advanced/<id>.json`, readable by
/// the owner only, and returns the path. It carries the swap's `swap_auth`,
/// which is issued once and which a cooperative refund or claim needs. Call it
/// before any money moves, and never log the response.
pub fn save_swap(
    network: Network,
    swap_index: u64,
    id: &str,
    response: &impl serde::Serialize,
) -> Result<PathBuf> {
    use std::io::Write;
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/swaps/advanced");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("{id}.json"));
    let record = serde_json::to_vec_pretty(&serde_json::json!({
        "swapIndex": swap_index,
        "makerUrl": maker_url(network),
        "response": response,
    }))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&path)
        .and_then(|mut file| file.write_all(&record))
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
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

/// `KALEIDO_NETWORK`: `signet`, the live KaleidoSwap maker, or `regtest`, this
/// repository's harness. Liquid has no signet, so the L-BTC side of a signet
/// swap is Liquid testnet.
pub fn network() -> Result<Network> {
    match optional_env("KALEIDO_NETWORK", "signet").as_str() {
        "signet" => Ok(Network::Signet),
        "regtest" => Ok(Network::Regtest),
        other => bail!(
            "KALEIDO_NETWORK={other}: these examples run against \"signet\" (the live \
             KaleidoSwap maker) or \"regtest\" (this repository's harness)"
        ),
    }
}

pub fn maker_url(network: Network) -> String {
    let default = match network {
        Network::Regtest => BOLTZ_REGTEST,
        _ => KALEIDOSWAP_SIGNET_URL_V2,
    };
    optional_env("KALEIDO_MAKER_URL", default)
}

pub fn api_client(network: Network) -> Result<BoltzApiClientV2> {
    sdk(
        BoltzApiClientV2::new(maker_url(network), Some(Duration::from_secs(30))),
        "build maker client",
    )
}

/// Our own view of Bitcoin. Signet settles on Mutinynet, never testnet3: the
/// two encode addresses identically, so a mismatch raises no error.
pub fn bitcoin_esplora(network: Network) -> EsploraBitcoinClient {
    let default = match network {
        Network::Regtest => "http://localhost:4002/api",
        _ => "https://esplora.mutinynet.kaleidoswap.com",
    };
    let url = optional_env("BITCOIN_ESPLORA_URL", default);
    EsploraBitcoinClient::new(network.into(), &url, 30)
}

/// Our own view of Liquid.
pub fn liquid_esplora(network: Network) -> EsploraLiquidClient {
    let default = match network {
        Network::Regtest => "http://localhost:4003/api",
        _ => "https://blockstream.info/liquidtestnet/api",
    };
    let url = optional_env("LIQUID_ESPLORA_URL", default);
    EsploraLiquidClient::new(network.into(), &url, 30)
}

/// The key at `KALEIDO_SWAP_INDEX`, one BIP85 child per swap: reusing an index
/// reuses claim and refund material.
pub fn swap_key(network: Network) -> Result<(u64, Keypair)> {
    let index = optional_u64("KALEIDO_SWAP_INDEX", 0)?;
    Ok((index, swap_key_at(network, index)?))
}

pub fn swap_key_at(network: Network, index: u64) -> Result<Keypair> {
    let mnemonic = required_env("KALEIDO_SWAP_MNEMONIC")?;
    let master = sdk(
        SwapMasterKey::from_mnemonic(&mnemonic, None, network),
        "load swap mnemonic",
    )?;
    sdk(master.derive_swapkey(index), "derive per-swap key")
}

/// Reads `name` as a Liquid address of `network`, so that a typo or an address
/// of another network fails here and not at the claim, after the payment.
pub fn liquid_address(name: &str, network: Network) -> Result<String> {
    let address = required_env(name)?;
    let chain = LiquidChain::from(network);
    kaleidoswap::elements::Address::parse_with_params(&address, chain.into())
        .with_context(|| format!("{name} is not a {chain:?} address"))?;
    Ok(address)
}

/// [`liquid_address`], for Bitcoin.
pub fn bitcoin_address(name: &str, network: Network) -> Result<String> {
    let address = required_env(name)?;
    let chain = BitcoinChain::from(network);
    address
        .parse::<kaleidoswap::bitcoin::Address<_>>()
        .with_context(|| format!("{name} is not a Bitcoin address"))?
        .require_network(chain.into())
        .with_context(|| format!("{name} is not a {chain:?} address"))?;
    Ok(address)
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
