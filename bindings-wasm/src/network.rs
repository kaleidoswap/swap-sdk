//! Networks, chains and the Esplora clients built for them.

use crate::convert::*;
use ::kaleidoswap::network::esplora::{EsploraBitcoinClient, EsploraLiquidClient};
use ::kaleidoswap::network::{Chain, Network};
use ::kaleidoswap::swaps::ChainClient as CoreChainClient;
use wasm_bindgen::prelude::*;

pub(crate) fn parse_network(s: &str) -> Result<Network, JsValue> {
    match s.to_lowercase().as_str() {
        "mainnet" => Ok(Network::Mainnet),
        "testnet" => Ok(Network::Testnet),
        "signet" => Ok(Network::Signet),
        "regtest" => Ok(Network::Regtest),
        other => Err(arg_err(format!("unknown network: {other}"))),
    }
}

pub(crate) fn build_chain(kind: &str, network: &str) -> Result<Chain, JsValue> {
    let net = parse_network(network)?;
    match kind.to_lowercase().as_str() {
        "bitcoin" | "btc" => Ok(Chain::Bitcoin(net.into())),
        "liquid" | "lbtc" | "l-btc" => Ok(Chain::Liquid(net.into())),
        other => Err(arg_err(format!("unknown chain kind: {other}"))),
    }
}

pub(crate) fn build_chain_client(
    network: &str,
    bitcoin_esplora_url: &Option<String>,
    liquid_esplora_url: &Option<String>,
    timeout_secs: Option<u64>,
) -> Result<CoreChainClient, JsValue> {
    let net = parse_network(network)?;
    let timeout = timeout_secs.unwrap_or(30);
    let mut cc = CoreChainClient::new();
    if let Some(url) = bitcoin_esplora_url {
        cc = cc.with_bitcoin(EsploraBitcoinClient::new(net.into(), url, timeout));
    }
    if let Some(url) = liquid_esplora_url {
        cc = cc.with_liquid(EsploraLiquidClient::new(net.into(), url, timeout));
    }
    Ok(cc)
}
