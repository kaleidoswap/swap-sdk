use crate::error::Error;
use crate::network::{
    BitcoinChain, BitcoinClient, LiquidChain, LiquidClient, OutputSpend, OutputStatus,
};
use crate::util::response_body;
use bitcoin::ScriptBuf;
use elements::hex::DisplayHex;
use elements::pset::serialize::Serialize;
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::Duration;

pub const DEFAULT_MAINNET_NODE: &str = "https://blockstream.info/api";
pub const DEFAULT_TESTNET_NODE: &str = "https://blockstream.info/testnet/api";
/// **KaleidoSwap's own** Esplora for the signet our maker settles on
/// ([Mutinynet](https://mutinynet.com)). Signets are defined by their
/// challenge, so this is not interchangeable with a vanilla-signet explorer —
/// it indexes specifically the chain the maker settles on.
///
/// Note the API lives at the root here, not under `/api` as on
/// blockstream.info.
pub const DEFAULT_SIGNET_NODE: &str = "https://esplora.mutinynet.kaleidoswap.com";
pub const DEFAULT_REGTEST_NODE: &str = "http://localhost:4002/api";
pub const DEFAULT_LIQUID_MAINNET_NODE: &str = "https://blockstream.info/liquid/api";
pub const DEFAULT_LIQUID_TESTNET_NODE: &str = "https://blockstream.info/liquidtestnet/api";
pub const DEFAULT_LIQUID_REGTEST_NODE: &str = "http://localhost:4003/api";

pub const DEFAULT_ESPLORA_TIMEOUT_SECS: u64 = 30;

/// The largest response body read from an Esplora: room for a raw transaction
/// of block size and for a page of address history.
const ESPLORA_RESPONSE_BODY_LIMIT: usize = 32 * 1024 * 1024;

/// The client used when the caller brings none: it follows no redirect. In the
/// browser `fetch` decides about redirects, and [`send`] refuses the answer of
/// one.
fn default_http_client() -> reqwest::Client {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            // Fails only where `reqwest::Client::new` panics too.
            .expect("reqwest client with a redirect policy and no other configuration")
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        reqwest::Client::new()
    }
}

/// An answer whose body has been read in full.
struct EsploraResponse {
    status: StatusCode,
    body: Vec<u8>,
}

impl EsploraResponse {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// This answer, or an error naming its status when it is not a success.
    fn ok(self) -> Result<Self, Error> {
        if self.status.is_success() {
            return Ok(self);
        }
        Err(Error::Esplora(format!(
            "Request failed ({}): {}",
            self.status,
            self.text().trim()
        )))
    }
}

/// Sends `request` and reads its body up to [`ESPLORA_RESPONSE_BODY_LIMIT`].
/// The answer of a redirect is an error, also when a caller's own client
/// followed it.
async fn send(
    client: &reqwest::Client,
    request: reqwest::RequestBuilder,
) -> Result<EsploraResponse, Error> {
    let request = request.build().map_err(|e| Error::Esplora(e.to_string()))?;
    let url = request.url().clone();
    let response = client
        .execute(request)
        .await
        .map_err(|e| Error::Esplora(e.to_string()))?;
    let status = response.status();
    if status.is_redirection() || response.url() != &url {
        return Err(Error::Esplora(format!(
            "Redirects are not followed (status {status})"
        )));
    }
    let body = response_body::reqwest_bytes(response, ESPLORA_RESPONSE_BODY_LIMIT, "Esplora")
        .await
        .map_err(|e| Error::Esplora(e.message()))?;
    Ok(EsploraResponse { status, body })
}

#[derive(Clone)]
pub struct EsploraBitcoinClient {
    client: reqwest::Client,
    base_url: String,
    timeout: Duration,
    network: BitcoinChain,
}

impl EsploraBitcoinClient {
    pub fn new(network: BitcoinChain, url: &str, timeout: u64) -> Self {
        Self::with_client(default_http_client(), network, url, timeout)
    }

    pub fn with_client(
        client: reqwest::Client,
        network: BitcoinChain,
        url: &str,
        timeout: u64,
    ) -> Self {
        Self {
            client,
            base_url: url.to_string(),
            timeout: Duration::from_secs(timeout),
            network,
        }
    }

    pub fn default(network: BitcoinChain, regtest_url: Option<&str>) -> Self {
        match network {
            BitcoinChain::Bitcoin => {
                Self::new(network, DEFAULT_MAINNET_NODE, DEFAULT_ESPLORA_TIMEOUT_SECS)
            }
            BitcoinChain::BitcoinTestnet => {
                Self::new(network, DEFAULT_TESTNET_NODE, DEFAULT_ESPLORA_TIMEOUT_SECS)
            }
            BitcoinChain::BitcoinSignet => {
                Self::new(network, DEFAULT_SIGNET_NODE, DEFAULT_ESPLORA_TIMEOUT_SECS)
            }
            BitcoinChain::BitcoinRegtest => Self::new(
                network,
                regtest_url.unwrap_or(DEFAULT_REGTEST_NODE),
                DEFAULT_ESPLORA_TIMEOUT_SECS,
            ),
        }
    }

    /// Whether this Esplora has `txid`, in its mempool or in a block.
    pub async fn has_tx(&self, txid: &bitcoin::Txid) -> Result<bool, Error> {
        fetch_has_tx(
            &self.client,
            &self.base_url,
            self.timeout,
            &txid.to_string(),
        )
        .await
    }

    /// `GET /fee-estimates`: fee rates in sat/vB by confirmation target in
    /// blocks. Entries that are not a positive, finite rate are left out.
    pub async fn fee_estimates(&self) -> Result<BTreeMap<u32, f64>, Error> {
        fetch_fee_estimates(&self.client, &self.base_url, self.timeout).await
    }

    /// The transactions that spend an output paying `address`.
    pub async fn spends_of_address(
        &self,
        address: &bitcoin::Address,
    ) -> Result<Vec<AddressSpend>, Error> {
        fetch_address_spends(
            &self.client,
            &self.base_url,
            self.timeout,
            &address.to_string(),
            &address.script_pubkey().to_hex_string(),
        )
        .await
    }

    fn extract_address_utxos(
        txs: &[Transaction],
        address: &str,
        confirmed_only: bool,
    ) -> Result<Vec<(bitcoin::OutPoint, bitcoin::TxOut)>, Error> {
        let mut result = Vec::new();

        for tx in txs {
            if confirmed_only && !tx.status.confirmed {
                continue;
            }
            for (vout, output) in tx.vout.iter().enumerate() {
                // Check if this output belongs to our address
                if output.scriptpubkey_address != address {
                    continue;
                }

                // Check if this output is spent by any confirmed transaction
                let is_spent = txs.iter().any(|spending_tx| {
                    let spends_our_output = spending_tx
                        .vin
                        .iter()
                        .any(|input| input.txid == tx.txid && input.vout == vout as u32);

                    spends_our_output && spending_tx.status.confirmed
                });

                if is_spent {
                    continue;
                }

                let txid = match bitcoin::Txid::from_str(&tx.txid) {
                    Ok(txid) => txid,
                    Err(e) => {
                        return Err(Error::Esplora(format!(
                            "Failed to parse txid {}: {e}",
                            tx.txid
                        )))
                    }
                };
                let script_pubkey = match ScriptBuf::from_hex(&output.scriptpubkey) {
                    Ok(script) => script,
                    Err(e) => {
                        return Err(Error::Esplora(format!(
                            "Failed to parse script pubkey {}: {e}",
                            output.scriptpubkey
                        )))
                    }
                };
                let out_point = bitcoin::OutPoint::new(txid, vout as u32);
                let tx_out = bitcoin::TxOut {
                    value: bitcoin::Amount::from_sat(output.value),
                    script_pubkey,
                };

                result.push((out_point, tx_out));
            }
        }

        Ok(result)
    }
}

#[macros::async_trait]
impl BitcoinClient for EsploraBitcoinClient {
    async fn get_address_balance(&self, address: &bitcoin::Address) -> Result<(u64, i64), Error> {
        let url = format!("{}/address/{}", self.base_url, address);
        let response = get_with_retry(&self.client, &url, self.timeout)
            .await?
            .ok()?;
        let address_info: AddressInfo = serde_json::from_str(&response.text())?;

        let confirmed_balance = address_info
            .chain_stats
            .funded_txo_sum
            .checked_sub(address_info.chain_stats.spent_txo_sum)
            .ok_or(Error::Generic(format!(
                "Confirmed spent {} > Confirmed funded {}",
                address_info.chain_stats.spent_txo_sum, address_info.chain_stats.funded_txo_sum
            )))?;
        let unconfirmed_balance = address_info.mempool_stats.funded_txo_sum as i64
            - address_info.mempool_stats.spent_txo_sum as i64;

        Ok((confirmed_balance, unconfirmed_balance))
    }

    async fn get_address_utxos(
        &self,
        address: &bitcoin::Address,
    ) -> Result<Vec<(bitcoin::OutPoint, bitcoin::TxOut)>, Error> {
        let url = format!("{}/address/{}/txs", self.base_url, address);
        let response = get_with_retry(&self.client, &url, self.timeout)
            .await?
            .ok()?;

        let txs: Vec<Transaction> = serde_json::from_str(&response.text())?;

        Self::extract_address_utxos(&txs, &address.to_string(), false)
    }

    async fn get_confirmed_address_utxos(
        &self,
        address: &bitcoin::Address,
    ) -> Result<Vec<(bitcoin::OutPoint, bitcoin::TxOut)>, Error> {
        let url = format!("{}/address/{}/txs", self.base_url, address);
        let response = get_with_retry(&self.client, &url, self.timeout)
            .await?
            .ok()?;

        let txs: Vec<Transaction> = serde_json::from_str(&response.text())?;

        Self::extract_address_utxos(&txs, &address.to_string(), true)
    }

    async fn get_tx(&self, txid: bitcoin::Txid) -> Result<bitcoin::Transaction, Error> {
        let url = format!("{}/tx/{txid}/raw", self.base_url);
        let response = get_with_retry(&self.client, &url, self.timeout)
            .await?
            .ok()?;
        let raw_tx = response.body;

        let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(&raw_tx)?;
        if tx.compute_txid() != txid {
            return Err(wrong_transaction(&txid));
        }
        Ok(tx)
    }

    async fn broadcast_tx(&self, signed_tx: &bitcoin::Transaction) -> Result<bitcoin::Txid, Error> {
        let tx_hex = signed_tx.serialize().to_lower_hex_string();
        let request = self
            .client
            .post(format!("{}/tx", self.base_url))
            .timeout(self.timeout)
            .body(tx_hex);
        let response = send(&self.client, request).await?;
        let (status, raw_text) = (response.status, response.text());
        parse_broadcast_response::<bitcoin::Txid>(status, &raw_text)
    }

    async fn get_tip_height(&self) -> Result<u32, Error> {
        fetch_tip_height(&self.client, &self.base_url, self.timeout).await
    }

    async fn get_output_status(
        &self,
        outpoint: &bitcoin::OutPoint,
        _script_pubkey: &bitcoin::Script,
    ) -> Result<Option<OutputStatus>, Error> {
        fetch_output_status(
            &self.client,
            &self.base_url,
            self.timeout,
            &outpoint.txid.to_string(),
            outpoint.vout,
        )
        .await
    }

    fn network(&self) -> BitcoinChain {
        self.network
    }
}

#[derive(Clone)]
pub struct EsploraLiquidClient {
    client: reqwest::Client,
    base_url: String,
    timeout: Duration,
    network: LiquidChain,
}

impl EsploraLiquidClient {
    pub fn new(network: LiquidChain, url: &str, timeout: u64) -> Self {
        Self::with_client(default_http_client(), network, url, timeout)
    }

    pub fn with_client(
        client: reqwest::Client,
        network: LiquidChain,
        url: &str,
        timeout: u64,
    ) -> Self {
        Self {
            client,
            base_url: url.to_string(),
            timeout: Duration::from_secs(timeout),
            network,
        }
    }

    /// Whether this Esplora has `txid`, in its mempool or in a block.
    pub async fn has_tx(&self, txid: &elements::Txid) -> Result<bool, Error> {
        fetch_has_tx(
            &self.client,
            &self.base_url,
            self.timeout,
            &txid.to_string(),
        )
        .await
    }

    /// `GET /fee-estimates`: fee rates in sat/vB by confirmation target in
    /// blocks. Entries that are not a positive, finite rate are left out.
    pub async fn fee_estimates(&self) -> Result<BTreeMap<u32, f64>, Error> {
        fetch_fee_estimates(&self.client, &self.base_url, self.timeout).await
    }

    /// The transactions that spend an output paying `address`.
    pub async fn spends_of_address(
        &self,
        address: &elements::Address,
    ) -> Result<Vec<AddressSpend>, Error> {
        fetch_address_spends(
            &self.client,
            &self.base_url,
            self.timeout,
            &address.to_string(),
            &elements::hex::DisplayHex::to_lower_hex_string(address.script_pubkey().as_bytes()),
        )
        .await
    }

    pub fn default(network: LiquidChain, regtest_url: Option<&str>) -> Self {
        match network {
            LiquidChain::Liquid => Self::new(
                network,
                DEFAULT_LIQUID_MAINNET_NODE,
                DEFAULT_ESPLORA_TIMEOUT_SECS,
            ),
            LiquidChain::LiquidTestnet => Self::new(
                network,
                DEFAULT_LIQUID_TESTNET_NODE,
                DEFAULT_ESPLORA_TIMEOUT_SECS,
            ),
            LiquidChain::LiquidRegtest => Self::new(
                network,
                regtest_url.unwrap_or(DEFAULT_LIQUID_REGTEST_NODE),
                DEFAULT_ESPLORA_TIMEOUT_SECS,
            ),
        }
    }
}

#[macros::async_trait]
impl LiquidClient for EsploraLiquidClient {
    async fn get_address_utxos(
        &self,
        address: &elements::Address,
    ) -> Result<Vec<(elements::OutPoint, elements::TxOut)>, Error> {
        let utxos_url = format!("{}/address/{}/utxo", self.base_url, address);
        let utxos_response = get_with_retry(&self.client, &utxos_url, self.timeout)
            .await?
            .ok()?;
        let utxos: Vec<Utxo> = serde_json::from_str(&utxos_response.text())?;
        let mut outputs = Vec::new();

        for utxo in utxos {
            let raw_tx_url = format!("{}/tx/{}/raw", self.base_url, utxo.txid);
            let raw_tx_response = get_with_retry(&self.client, &raw_tx_url, self.timeout)
                .await?
                .ok()?;
            let raw_tx = raw_tx_response.body;
            let tx: elements::Transaction = elements::encode::deserialize(&raw_tx)?;
            if let Some(output) = tx.output.get(utxo.vout as usize) {
                if output.script_pubkey == address.script_pubkey() {
                    outputs.push((
                        elements::OutPoint::new(tx.txid(), utxo.vout),
                        output.clone(),
                    ));
                }
            }
        }

        Ok(outputs)
    }

    async fn get_genesis_hash(&self) -> Result<elements::BlockHash, Error> {
        let url = format!("{}/block-height/0", self.base_url);
        let response = get_with_retry(&self.client, &url, self.timeout)
            .await?
            .ok()?;
        let text = response.text();
        Ok(elements::BlockHash::from_str(&text)?)
    }

    async fn get_tx(&self, txid: elements::Txid) -> Result<elements::Transaction, Error> {
        let url = format!("{}/tx/{txid}/raw", self.base_url);
        let response = get_with_retry(&self.client, &url, self.timeout)
            .await?
            .ok()?;
        let raw_tx = response.body;

        let tx: elements::Transaction = elements::encode::deserialize(&raw_tx)?;
        if tx.txid() != txid {
            return Err(wrong_transaction(&txid));
        }
        Ok(tx)
    }

    async fn broadcast_tx(&self, signed_tx: &elements::Transaction) -> Result<String, Error> {
        let url = format!("{}/tx", self.base_url);
        let tx_hex = signed_tx.serialize().to_lower_hex_string();
        let request = self.client.post(url).timeout(self.timeout).body(tx_hex);
        let response = send(&self.client, request).await?;
        let (status, raw_text) = (response.status, response.text());
        let txid = parse_broadcast_response::<elements::Txid>(status, &raw_text)?;
        Ok(txid.to_string())
    }

    async fn get_tip_height(&self) -> Result<u32, Error> {
        fetch_tip_height(&self.client, &self.base_url, self.timeout).await
    }

    async fn get_output_status(
        &self,
        outpoint: &elements::OutPoint,
        _script_pubkey: &elements::Script,
    ) -> Result<Option<OutputStatus>, Error> {
        fetch_output_status(
            &self.client,
            &self.base_url,
            self.timeout,
            &outpoint.txid.to_string(),
            outpoint.vout,
        )
        .await
    }

    fn network(&self) -> LiquidChain {
        self.network
    }
}

fn wrong_transaction(requested: &impl std::fmt::Display) -> Error {
    Error::Esplora(format!(
        "Server returned a different transaction than {requested}"
    ))
}

/// `GET /blocks/tip/height`: a bare decimal height.
async fn fetch_tip_height(
    client: &reqwest::Client,
    base_url: &str,
    timeout: Duration,
) -> Result<u32, Error> {
    let url = format!("{base_url}/blocks/tip/height");
    let response = get_with_retry(client, &url, timeout).await?;
    let status = response.status;
    let body = response.text();
    if !status.is_success() {
        return Err(Error::Esplora(format!(
            "Tip height request failed ({status}): {}",
            body.trim()
        )));
    }
    parse_tip_height(&body)
}

async fn fetch_fee_estimates(
    client: &reqwest::Client,
    base_url: &str,
    timeout: Duration,
) -> Result<BTreeMap<u32, f64>, Error> {
    let url = format!("{base_url}/fee-estimates");
    let response = get_with_retry(client, &url, timeout).await?;
    let status = response.status;
    let body = response.text();
    if !status.is_success() {
        return Err(Error::Esplora(format!(
            "Fee estimates request failed ({status}): {}",
            body.trim()
        )));
    }
    parse_fee_estimates(&body)
}

/// The body of `GET /fee-estimates`, an object of target → sat/vB. Keys that
/// are not a block count and rates that are not positive and finite are
/// dropped; a body that is not such an object is an error.
fn parse_fee_estimates(body: &str) -> Result<BTreeMap<u32, f64>, Error> {
    let raw: BTreeMap<String, serde_json::Value> = serde_json::from_str(body)
        .map_err(|e| Error::Esplora(format!("Failed to parse fee estimates: {e}")))?;
    Ok(raw
        .into_iter()
        .filter_map(|(target, rate)| {
            let target = target.parse::<u32>().ok().filter(|t| *t > 0)?;
            let rate = rate.as_f64().filter(|r| r.is_finite() && *r > 0.0)?;
            Some((target, rate))
        })
        .collect())
}

fn parse_tip_height(body: &str) -> Result<u32, Error> {
    body.trim()
        .parse::<u32>()
        .map_err(|e| Error::Esplora(format!("Failed to parse tip height {body:?}: {e}")))
}

/// `GET /tx/:txid`, which answers 404 for a transaction the server has
/// neither in its mempool nor in a block. `/tx/:txid/status` cannot tell:
/// it answers an unknown txid as unconfirmed.
async fn fetch_has_tx(
    client: &reqwest::Client,
    base_url: &str,
    timeout: Duration,
    txid: &str,
) -> Result<bool, Error> {
    let response = get_with_retry(client, &format!("{base_url}/tx/{txid}"), timeout).await?;
    let status = response.status;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if !status.is_success() {
        return Err(Error::Esplora(format!(
            "Transaction lookup failed ({status}): {}",
            response.text().trim()
        )));
    }
    Ok(true)
}

/// A transaction that spends an output paying a given address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressSpend {
    pub txid: String,
    /// The outputs it spends, as txid and index.
    pub inputs: Vec<(String, u32)>,
    /// The hex scripts its outputs pay, in output order.
    pub output_scripts: Vec<String>,
}

/// The transactions among `GET /address/:address/txs` with an input whose
/// previous output pays `script_hex`.
async fn fetch_address_spends(
    client: &reqwest::Client,
    base_url: &str,
    timeout: Duration,
    address: &str,
    script_hex: &str,
) -> Result<Vec<AddressSpend>, Error> {
    let url = format!("{base_url}/address/{address}/txs");
    let response = get_with_retry(client, &url, timeout).await?;
    let status = response.status;
    let body = response.text();
    if !status.is_success() {
        return Err(Error::Esplora(format!(
            "Address history request failed ({status}): {}",
            body.trim()
        )));
    }
    Ok(address_spends(serde_json::from_str(&body)?, script_hex))
}

fn address_spends(txs: Vec<AddressTx>, script_hex: &str) -> Vec<AddressSpend> {
    txs.into_iter()
        .filter(|tx| {
            tx.vin.iter().any(|input| {
                input
                    .prevout
                    .as_ref()
                    .is_some_and(|prevout| prevout.scriptpubkey.eq_ignore_ascii_case(script_hex))
            })
        })
        .map(|tx| AddressSpend {
            txid: tx.txid,
            inputs: tx.vin.into_iter().map(|i| (i.txid, i.vout)).collect(),
            output_scripts: tx.vout.into_iter().map(|out| out.scriptpubkey).collect(),
        })
        .collect()
}

/// `GET /tx/:txid` and `GET /tx/:txid/outspend/:vout`, combined into one
/// [`OutputStatus`].
///
/// Presence and inclusion come from `/tx/:txid`, which answers 404 for a
/// transaction the server has never seen; that is `None`. `/tx/:txid/status`
/// cannot be used for this, since it answers an unknown txid as unconfirmed.
/// An output index the transaction does not have is an error, since the
/// caller named a specific output.
async fn fetch_output_status(
    client: &reqwest::Client,
    base_url: &str,
    timeout: Duration,
    txid: &str,
    vout: u32,
) -> Result<Option<OutputStatus>, Error> {
    let tx_url = format!("{base_url}/tx/{txid}");
    let response = get_with_retry(client, &tx_url, timeout).await?;
    let http_status = response.status;
    let body = response.text();
    if http_status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !http_status.is_success() {
        return Err(Error::Esplora(format!(
            "Transaction request failed ({http_status}): {}",
            body.trim()
        )));
    }
    let tx: TxWithStatus = serde_json::from_str(&body)?;
    if vout as usize >= tx.vout.len() {
        return Err(Error::Esplora(format!(
            "Transaction {txid} has no output {vout} (it has {})",
            tx.vout.len()
        )));
    }

    let outspend_url = format!("{base_url}/tx/{txid}/outspend/{vout}");
    let response = get_with_retry(client, &outspend_url, timeout).await?;
    let http_status = response.status;
    let body = response.text();
    if !http_status.is_success() {
        return Err(Error::Esplora(format!(
            "Output spend request failed ({http_status}): {}",
            body.trim()
        )));
    }
    let outspend: OutSpend = serde_json::from_str(&body)?;
    Ok(Some(output_status_from(&tx.status, &outspend)))
}

fn output_status_from(tx_status: &TxStatus, outspend: &OutSpend) -> OutputStatus {
    OutputStatus {
        // A source that reports `confirmed` without a height is not giving
        // evidence of inclusion; treat it as unconfirmed.
        block_height: tx_status.block_height.filter(|_| tx_status.confirmed),
        spend: match (outspend.spent, &outspend.status) {
            (false, _) => OutputSpend::Unspent,
            (true, Some(status)) if status.confirmed => OutputSpend::SpentConfirmed,
            (true, _) => OutputSpend::SpentUnconfirmed,
        },
    }
}

/// Esplora answers a rejected broadcast with a non-2xx status and the node's
/// error text as the body, so the status must be checked before the body is
/// read as a txid.
fn parse_broadcast_response<T: FromStr>(status: reqwest::StatusCode, body: &str) -> Result<T, Error>
where
    T::Err: std::fmt::Display,
{
    let body = body.trim();
    if !status.is_success() {
        return Err(Error::Esplora(format!(
            "Broadcast rejected ({status}): {body}"
        )));
    }
    T::from_str(body).map_err(|e| Error::Esplora(format!("Failed to parse txid {body}: {e}")))
}

async fn get_with_retry(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<EsploraResponse, Error> {
    let mut attempt = 0;
    loop {
        let response = send(client, client.get(url).timeout(timeout)).await?;

        let level = if response.status == 200 {
            log::Level::Trace
        } else {
            log::Level::Info
        };
        log::log!(
            level,
            "{} status_code:{} - body bytes:{}",
            url,
            response.status,
            response.body.len(),
        );

        // 429 Too many requests
        // 503 Service Temporarily Unavailable
        if response.status == 429 || response.status == 503 {
            if attempt > 6 {
                log::warn!("{url} tried 6 times, failing");
                return Err(Error::Esplora("Too many retries".to_string()));
            }
            let secs = 1 << attempt;

            log::debug!("{url} waiting {secs}");

            async_sleep(secs * 1000).await;
            attempt += 1;
        } else {
            return Ok(response);
        }
    }
}

// based on https://users.rust-lang.org/t/rust-wasm-async-sleeping-for-100-milli-seconds-goes-up-to-1-minute/81177
// TODO remove/handle/justify unwraps
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub async fn async_sleep(millis: i32) {
    let mut cb = |resolve: js_sys::Function, _reject: js_sys::Function| {
        web_sys::window()
            .unwrap()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, millis)
            .unwrap();
    };
    let p = js_sys::Promise::new(&mut cb);
    wasm_bindgen_futures::JsFuture::from(p).await.unwrap();
}
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub async fn async_sleep(millis: i32) {
    tokio::time::sleep(tokio::time::Duration::from_millis(millis as u64)).await;
}

#[derive(Debug, Deserialize)]
struct AddressInfo {
    chain_stats: Stats,
    mempool_stats: Stats,
}

#[derive(Debug, Deserialize)]
struct Stats {
    funded_txo_sum: u64,
    spent_txo_sum: u64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Transaction {
    pub txid: String,
    pub vin: Vec<Input>,
    pub vout: Vec<Output>,
    pub status: Status,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Input {
    pub txid: String,
    pub vout: u32,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Output {
    pub scriptpubkey: String,
    pub scriptpubkey_address: String,
    pub value: u64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Status {
    pub confirmed: bool,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Utxo {
    pub txid: String,
    pub vout: u32,
}

/// A transaction as `GET /address/:address/txs` lists it, reduced to what
/// [`fetch_address_spends`] reads.
#[derive(Debug, Deserialize)]
struct AddressTx {
    txid: String,
    vin: Vec<AddressTxIn>,
    vout: Vec<AddressTxOut>,
}

#[derive(Debug, Deserialize)]
struct AddressTxIn {
    #[serde(default)]
    txid: String,
    #[serde(default)]
    vout: u32,
    #[serde(default)]
    prevout: Option<AddressTxOut>,
}

#[derive(Debug, Deserialize)]
struct AddressTxOut {
    #[serde(default)]
    scriptpubkey: String,
}

/// A transaction as `GET /tx/:txid` returns it, reduced to what
/// [`fetch_output_status`] reads.
#[derive(Debug, Deserialize)]
struct TxWithStatus {
    status: TxStatus,
    vout: Vec<serde_json::Value>,
}

/// The `status` object of `GET /tx/:txid`.
#[derive(Debug, Deserialize, Clone)]
struct TxStatus {
    confirmed: bool,
    #[serde(default)]
    block_height: Option<u32>,
}

/// `GET /tx/:txid/outspend/:vout`.
#[derive(Debug, Deserialize, Clone)]
struct OutSpend {
    spent: bool,
    #[serde(default)]
    status: Option<Status>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[macros::test_all]
    fn an_address_spend_names_the_outputs_it_spends() {
        let txs = serde_json::from_value(serde_json::json!([
            {"txid": "funding", "vin": [{"txid": "wallet", "vout": 0,
                "prevout": {"scriptpubkey": "0014aa"}}],
             "vout": [{"scriptpubkey": "5120bb", "value": 1}]},
            {"txid": "claim", "vin": [{"txid": "funding", "vout": 3,
                "prevout": {"scriptpubkey": "5120BB"}}],
             "vout": [{"scriptpubkey": "0014cc", "value": 1}]},
        ]))
        .unwrap();
        assert_eq!(
            address_spends(txs, "5120bb"),
            vec![AddressSpend {
                txid: "claim".into(),
                inputs: vec![("funding".into(), 3)],
                output_scripts: vec!["0014cc".into()],
            }]
        );
    }

    /// The signet default must be our own Esplora for the maker's chain
    /// (Mutinynet) — never a testnet3 or vanilla-signet explorer, and never a
    /// third party for the network we operate.
    #[test]
    fn signet_default_points_at_kaleidoswap_esplora() {
        let client = EsploraBitcoinClient::default(BitcoinChain::BitcoinSignet, None);
        assert_eq!(client.base_url, DEFAULT_SIGNET_NODE);
        assert_eq!(client.base_url, "https://esplora.mutinynet.kaleidoswap.com");
        assert_eq!(client.network, BitcoinChain::BitcoinSignet);
        assert_ne!(client.base_url, DEFAULT_TESTNET_NODE);
    }

    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

    #[macros::async_test_all]
    async fn test_esplora_default_clients() {
        let esplora_client = EsploraBitcoinClient::default(BitcoinChain::Bitcoin, None);
        assert!(esplora_client
            .get_address_balance(
                &bitcoin::Address::from_str("bc1qlaghkgntxw84d8jfv45deup7v32dfmncs7t3ct")
                    .unwrap()
                    .assume_checked()
            )
            .await
            .is_ok());

        let esplora_client = EsploraLiquidClient::default(LiquidChain::Liquid, None);
        assert_eq!(
            esplora_client.get_genesis_hash().await.unwrap().to_string(),
            "1466275836220db2944ca059a3a10ef6fd2ea684b0688d2c379296888a206003"
        );
    }

    #[macros::test_all]
    fn fee_estimates_keep_only_usable_entries() {
        let parsed =
            parse_fee_estimates(r#"{"1": 12.5, "2": 10, "6": 0, "x": 3, "144": -1, "25": 1.01}"#)
                .unwrap();
        assert_eq!(
            parsed.into_iter().collect::<Vec<_>>(),
            vec![(1, 12.5), (2, 10.0), (25, 1.01)]
        );
        assert!(parse_fee_estimates("{}").unwrap().is_empty());
        assert!(parse_fee_estimates("<html>").is_err());
        assert!(parse_fee_estimates("[1, 2]").is_err());
    }

    #[macros::test_all]
    fn tip_height_parses_bare_decimal_only() {
        assert_eq!(parse_tip_height("812345\n").unwrap(), 812345);
        assert_eq!(parse_tip_height("0").unwrap(), 0);
        assert!(parse_tip_height("").is_err());
        assert!(parse_tip_height("<html>").is_err());
        assert!(parse_tip_height("-1").is_err());
    }

    /// Inclusion needs a height: a `confirmed` flag with no `block_height` is
    /// not evidence, and any spend, confirmed or in the mempool, is a conflict.
    #[macros::test_all]
    fn output_status_requires_a_height_and_flags_any_spend() {
        let confirmed: TxStatus = serde_json::from_str(
            r#"{"confirmed":true,"block_height":100,"block_hash":"x","block_time":1}"#,
        )
        .unwrap();
        let mempool: TxStatus = serde_json::from_str(r#"{"confirmed":false}"#).unwrap();
        let odd: TxStatus = serde_json::from_str(r#"{"confirmed":true}"#).unwrap();
        let unspent: OutSpend = serde_json::from_str(r#"{"spent":false}"#).unwrap();
        let spent_in_mempool: OutSpend = serde_json::from_str(
            r#"{"spent":true,"txid":"abcd","vin":0,"status":{"confirmed":false}}"#,
        )
        .unwrap();

        let spent_in_block: OutSpend = serde_json::from_str(
            r#"{"spent":true,"txid":"abcd","vin":0,"status":{"confirmed":true,"block_height":101}}"#,
        )
        .unwrap();

        let status = output_status_from(&confirmed, &unspent);
        assert_eq!(status.block_height, Some(100));
        assert_eq!(status.spend, OutputSpend::Unspent);
        assert_eq!(status.confirmations(100), 1);
        assert_eq!(status.confirmations(105), 6);
        assert_eq!(status.confirmations(99), 1);

        let status = output_status_from(&mempool, &spent_in_mempool);
        assert_eq!(status.block_height, None);
        assert_eq!(status.spend, OutputSpend::SpentUnconfirmed);
        assert_eq!(status.confirmations(1_000), 0);

        assert_eq!(
            output_status_from(&confirmed, &spent_in_block).spend,
            OutputSpend::SpentConfirmed
        );

        assert_eq!(output_status_from(&odd, &unspent).block_height, None);
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    mod transport {
        use super::*;
        use std::io::{Read, Write};

        /// Answers every request with `response` and closes.
        fn serve(response: impl Into<Vec<u8>>) -> String {
            let response = response.into();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let _ = stream.read(&mut [0u8; 4096]);
                    let _ = stream.write_all(&response);
                }
            });
            base
        }

        fn answer(status: &str, headers: &str, body: &str) -> String {
            format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }

        #[macros::async_test]
        async fn redirects_are_refused_whoever_builds_the_client() {
            let target = serve(answer("200 OK", "", "100"));
            let base = serve(answer(
                "302 Found",
                &format!("Location: {target}/blocks/tip/height\r\n"),
                "",
            ));
            let network = BitcoinChain::BitcoinRegtest;
            for client in [
                EsploraBitcoinClient::new(network, &base, 5),
                EsploraBitcoinClient::with_client(reqwest::Client::new(), network, &base, 5),
            ] {
                let error = client.get_tip_height().await.unwrap_err();
                assert!(error.message().contains("Redirects"), "{error:?}");
            }
            let direct = EsploraBitcoinClient::new(network, &target, 5);
            assert_eq!(direct.get_tip_height().await.unwrap(), 100);
        }

        #[macros::async_test]
        async fn an_oversized_body_is_refused() {
            let base = serve(format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                ESPLORA_RESPONSE_BODY_LIMIT + 1
            ));
            let client = EsploraBitcoinClient::new(BitcoinChain::BitcoinRegtest, &base, 5);
            let error = client.get_tip_height().await.unwrap_err();
            assert!(error.message().contains("limit"), "{error:?}");
        }

        #[macros::async_test]
        async fn a_failed_read_names_its_status() {
            let base = serve(answer("500 Internal Server Error", "", "boom"));
            let client = EsploraLiquidClient::new(LiquidChain::LiquidRegtest, &base, 5);
            let error = client.get_genesis_hash().await.unwrap_err();
            assert!(matches!(error, Error::Esplora(_)), "{error:?}");
            assert!(error.message().contains("500"), "{error:?}");
        }

        #[macros::async_test]
        async fn a_transaction_other_than_the_requested_one_is_refused() {
            let tx = bitcoin::Transaction {
                version: bitcoin::transaction::Version::TWO,
                lock_time: bitcoin::absolute::LockTime::ZERO,
                input: vec![bitcoin::TxIn::default()],
                output: vec![],
            };
            let raw = bitcoin::consensus::serialize(&tx);
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                raw.len()
            )
            .into_bytes();
            response.extend_from_slice(&raw);
            let base = serve(response);
            let client = EsploraBitcoinClient::new(BitcoinChain::BitcoinRegtest, &base, 5);
            assert_eq!(client.get_tx(tx.compute_txid()).await.unwrap(), tx);
            let requested = bitcoin::Txid::from_str(&"ab".repeat(32)).unwrap();
            let error = client.get_tx(requested).await.unwrap_err();
            assert!(
                error.message().contains("different transaction"),
                "{error:?}"
            );
        }
    }

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    mod output_status {
        use super::*;
        use crate::util::http_stub::stub_esplora;

        fn client(routes: Vec<(String, u16, String)>) -> EsploraBitcoinClient {
            EsploraBitcoinClient::new(BitcoinChain::BitcoinSignet, &stub_esplora(routes), 5)
        }

        fn outpoint(txid: &str, vout: u32) -> bitcoin::OutPoint {
            bitcoin::OutPoint {
                txid: bitcoin::Txid::from_str(txid).unwrap(),
                vout,
            }
        }

        fn tx_body(txid: &str, status: &str, outputs: usize) -> String {
            let vout = vec![r#"{"scriptpubkey":"0014ff","value":1000}"#; outputs].join(",");
            format!(r#"{{"txid":"{txid}","status":{status},"vout":[{vout}]}}"#)
        }

        /// Esplora answers an unknown txid as unconfirmed on `/status` and
        /// unspent on `/outspend`; only `/tx/:txid` says it does not know it.
        #[macros::async_test]
        async fn output_status_is_none_for_a_transaction_the_server_never_saw() {
            let txid = "aa".repeat(32);
            let client = client(vec![
                (
                    format!("/tx/{txid}/status"),
                    200,
                    r#"{"confirmed":false}"#.into(),
                ),
                (
                    format!("/tx/{txid}/outspend/0"),
                    200,
                    r#"{"spent":false}"#.into(),
                ),
            ]);
            let status = client
                .get_output_status(&outpoint(&txid, 0), bitcoin::Script::new())
                .await
                .unwrap();
            assert_eq!(status, None);
        }

        #[macros::async_test]
        async fn output_status_of_a_mempool_transaction_has_no_height() {
            let txid = "bb".repeat(32);
            let client = client(vec![
                (
                    format!("/tx/{txid}"),
                    200,
                    tx_body(&txid, r#"{"confirmed":false}"#, 2),
                ),
                (
                    format!("/tx/{txid}/outspend/1"),
                    200,
                    r#"{"spent":false}"#.into(),
                ),
            ]);
            let status = client
                .get_output_status(&outpoint(&txid, 1), bitcoin::Script::new())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.block_height, None);
            assert_eq!(status.spend, OutputSpend::Unspent);
        }

        #[macros::async_test]
        async fn output_status_of_a_confirmed_transaction_carries_its_height() {
            let txid = "cc".repeat(32);
            let client = client(vec![
                (
                    format!("/tx/{txid}"),
                    200,
                    tx_body(
                        &txid,
                        r#"{"confirmed":true,"block_height":812345,"block_hash":"x","block_time":1}"#,
                        1,
                    ),
                ),
                (
                    format!("/tx/{txid}/outspend/0"),
                    200,
                    r#"{"spent":true,"txid":"abcd","vin":0,"status":{"confirmed":false}}"#.into(),
                ),
            ]);
            let status = client
                .get_output_status(&outpoint(&txid, 0), bitcoin::Script::new())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.block_height, Some(812345));
            assert_eq!(status.spend, OutputSpend::SpentUnconfirmed);
        }

        #[macros::async_test]
        async fn output_status_errors_on_an_output_the_transaction_does_not_have() {
            let txid = "dd".repeat(32);
            let client = client(vec![
                (
                    format!("/tx/{txid}"),
                    200,
                    tx_body(&txid, r#"{"confirmed":false}"#, 2),
                ),
                (
                    format!("/tx/{txid}/outspend/2"),
                    200,
                    r#"{"spent":false}"#.into(),
                ),
            ]);
            let err = client
                .get_output_status(&outpoint(&txid, 2), bitcoin::Script::new())
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Esplora(_)), "{err:?}");
            assert!(err.message().contains("no output 2"), "{err:?}");
        }

        #[macros::async_test]
        async fn output_status_reports_a_server_error() {
            let txid = "ee".repeat(32);
            let client = client(vec![(format!("/tx/{txid}"), 500, "boom".into())]);
            let err = client
                .get_output_status(&outpoint(&txid, 0), bitcoin::Script::new())
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Esplora(_)), "{err:?}");
        }
    }

    #[macros::test_all]
    fn broadcast_response_rejects_error_status() {
        let txid = "1111111111111111111111111111111111111111111111111111111111111111";
        let ok = parse_broadcast_response::<elements::Txid>(reqwest::StatusCode::OK, txid).unwrap();
        assert_eq!(ok.to_string(), txid);

        let body = "sendrawtransaction RPC error: bad-txns-inputs-missing-or-spent";
        let err =
            parse_broadcast_response::<elements::Txid>(reqwest::StatusCode::BAD_REQUEST, body)
                .unwrap_err();
        assert!(err.message().contains("bad-txns-inputs-missing-or-spent"));

        // A 200 whose body is not a txid is not a broadcast either.
        assert!(parse_broadcast_response::<elements::Txid>(reqwest::StatusCode::OK, body).is_err());
        assert!(parse_broadcast_response::<bitcoin::Txid>(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            txid
        )
        .is_err());
    }

    #[macros::test_all]
    fn test_extract_address_utxos() {
        let our_script_hex = "aaaa";
        let other_script_hex = "bbbb";
        let our_address = "test_address";
        let other_address = "other_address";

        let txid_1 = "1111111111111111111111111111111111111111111111111111111111111111";
        let txid_2 = "2222222222222222222222222222222222222222222222222222222222222222";
        let txid_3 = "3333333333333333333333333333333333333333333333333333333333333333";
        let txid_4 = "4444444444444444444444444444444444444444444444444444444444444444";
        let txid_confirmed_spend =
            "5555555555555555555555555555555555555555555555555555555555555555";
        let txid_unconfirmed_spend =
            "6666666666666666666666666666666666666666666666666666666666666666";

        // Pending tx with unspent output
        let tx1 = Transaction {
            txid: txid_1.to_string(),
            vin: vec![Input {
                txid: "1".to_string(),
                vout: 0,
            }],
            vout: vec![Output {
                scriptpubkey: our_script_hex.to_string(),
                scriptpubkey_address: our_address.to_string(),
                value: 1000,
            }],
            status: Status { confirmed: false },
        };

        // Confirmed tx with unspent output
        let tx2 = Transaction {
            txid: txid_2.to_string(),
            vin: vec![Input {
                txid: "2".to_string(),
                vout: 0,
            }],
            vout: vec![Output {
                scriptpubkey: our_script_hex.to_string(),
                scriptpubkey_address: our_address.to_string(),
                value: 2000,
            }],
            status: Status { confirmed: true },
        };

        // Confirmed tx with unconfirmed spend
        let tx3 = Transaction {
            txid: txid_3.to_string(),
            vin: vec![Input {
                txid: "3".to_string(),
                vout: 0,
            }],
            vout: vec![Output {
                scriptpubkey: our_script_hex.to_string(),
                scriptpubkey_address: our_address.to_string(),
                value: 5000,
            }],
            status: Status { confirmed: true },
        };

        // Confirmed tx with confirmed spend
        let tx4 = Transaction {
            txid: txid_4.to_string(),
            vin: vec![Input {
                txid: "4".to_string(),
                vout: 0,
            }],
            vout: vec![Output {
                scriptpubkey: our_script_hex.to_string(),
                scriptpubkey_address: our_address.to_string(),
                value: 4500,
            }],
            status: Status { confirmed: true },
        };

        // Confirmed spending tx for tx4's output
        let spending_tx = Transaction {
            txid: txid_confirmed_spend.to_string(),
            vin: vec![Input {
                txid: txid_4.to_string(),
                vout: 0,
            }],
            vout: vec![Output {
                scriptpubkey: other_script_hex.to_string(),
                scriptpubkey_address: other_address.to_string(),
                value: 4000,
            }],
            status: Status { confirmed: true },
        };

        // Pending spending tx for tx3's output
        let pending_spending_tx = Transaction {
            txid: txid_unconfirmed_spend.to_string(),
            vin: vec![Input {
                txid: txid_3.to_string(),
                vout: 0,
            }],
            vout: vec![Output {
                scriptpubkey: other_script_hex.to_string(),
                scriptpubkey_address: other_address.to_string(),
                value: 4950,
            }],
            status: Status { confirmed: false },
        };

        // Call the updated method
        let utxo_pairs = EsploraBitcoinClient::extract_address_utxos(
            &[
                tx1.clone(),
                tx2.clone(),
                tx3.clone(),
                tx4.clone(),
                spending_tx.clone(),
                pending_spending_tx.clone(),
            ],
            our_address,
            false,
        )
        .unwrap();

        assert_eq!(utxo_pairs.len(), 3);

        let confirmed_pairs = EsploraBitcoinClient::extract_address_utxos(
            &[
                tx1.clone(),
                tx2.clone(),
                tx3.clone(),
                tx4.clone(),
                spending_tx.clone(),
                pending_spending_tx.clone(),
            ],
            our_address,
            true,
        )
        .unwrap();

        assert_eq!(confirmed_pairs.len(), 2);
        assert!(confirmed_pairs.iter().all(|(outpoint, _)| {
            outpoint.txid.to_string() == tx2.txid || outpoint.txid.to_string() == tx3.txid
        }));

        // Pending tx with unspent output
        assert!(utxo_pairs
            .iter()
            .any(|(outpoint, _)| outpoint.txid.to_string() == tx1.txid));

        // Confirmed tx with unspent output
        assert!(utxo_pairs
            .iter()
            .any(|(outpoint, _)| outpoint.txid.to_string() == tx2.txid));

        // Confirmed tx with unconfirmed spend
        assert!(utxo_pairs
            .iter()
            .any(|(outpoint, _)| outpoint.txid.to_string() == tx3.txid));

        // Make sure tx4 is NOT in the result (because it's spent by a confirmed tx)
        assert!(!utxo_pairs
            .iter()
            .any(|(outpoint, _)| outpoint.txid.to_string() == tx4.txid));
    }
}
