// use electrum_client::raw_client::RawClient;

use super::{BitcoinChain, BitcoinClient, LiquidChain, LiquidClient, OutputSpend, OutputStatus};
use crate::error::Error;
use bitcoin::hashes::Hash as _;
use bitcoin::{Address, ScriptBuf, Transaction, Txid};
use electrum_client::{ElectrumApi, GetHistoryRes};
use elements::encode::{serialize, Decodable};
use std::collections::{HashMap, HashSet};

pub const DEFAULT_MAINNET_NODE: &str = "wes.bullbitcoin.com:50002";
pub const DEFAULT_TESTNET_NODE: &str = "electrum.blockstream.info:60002";
pub const DEFAULT_REGTEST_NODE: &str = "localhost:19001";
pub const DEFAULT_LIQUID_MAINNET_NODE: &str = "blockstream.info:995";
pub const DEFAULT_LIQUID_TESTNET_NODE: &str = "blockstream.info:465";
pub const DEFAULT_LIQUID_REGTEST_NODE: &str = "localhost:19002";

pub const DEFAULT_ELECTRUM_TIMEOUT: u8 = 10;

#[derive(Debug, Clone)]
enum ElectrumUrl {
    Tls(String, bool), // the bool value indicates if the domain name should be validated
    Plaintext(String),
}

impl ElectrumUrl {
    pub fn build_client(&self, timeout: u8) -> Result<electrum_client::Client, Error> {
        let builder = electrum_client::ConfigBuilder::new();
        let builder = builder.timeout(Some(std::time::Duration::from_secs(timeout as u64)));
        let (url, builder) = match self {
            ElectrumUrl::Tls(url, validate) => {
                (format!("ssl://{url}"), builder.validate_domain(*validate))
            }
            ElectrumUrl::Plaintext(url) => (format!("tcp://{url}"), builder),
        };
        Ok(electrum_client::Client::from_config(&url, builder.build())?)
    }
}

pub struct ElectrumBitcoinClient {
    inner: electrum_client::Client,
    network: BitcoinChain,
}

impl ElectrumBitcoinClient {
    pub fn default(network: BitcoinChain, regtest_url: Option<&str>) -> Result<Self, Error> {
        match network {
            BitcoinChain::Bitcoin => Self::new(
                network,
                DEFAULT_MAINNET_NODE,
                true,
                true,
                DEFAULT_ELECTRUM_TIMEOUT,
            ),
            BitcoinChain::BitcoinTestnet => Self::new(
                network,
                DEFAULT_TESTNET_NODE,
                true,
                true,
                DEFAULT_ELECTRUM_TIMEOUT,
            ),
            // Mutinynet publishes an Esplora API but no public Electrum server,
            // and pointing at a vanilla-signet server would silently query a
            // different chain. Refuse rather than guess.
            BitcoinChain::BitcoinSignet => Err(Error::Protocol(
                "no default Electrum server for signet — pass an explicit URL \
                 to ElectrumBitcoinClient::new, or use EsploraBitcoinClient"
                    .to_string(),
            )),
            BitcoinChain::BitcoinRegtest => Self::new(
                network,
                regtest_url.unwrap_or(DEFAULT_REGTEST_NODE),
                false,
                false,
                DEFAULT_ELECTRUM_TIMEOUT,
            ),
        }
    }

    pub fn new(
        network: BitcoinChain,
        electrum_url: &str,
        tls: bool,
        validate_domain: bool,
        timeout: u8,
    ) -> Result<Self, Error> {
        let electrum_url = match tls {
            true => ElectrumUrl::Tls(electrum_url.into(), validate_domain),
            false => ElectrumUrl::Plaintext(electrum_url.into()),
        };
        Ok(Self {
            inner: electrum_url.build_client(timeout)?,
            network,
        })
    }

    fn address_utxos(
        &self,
        address: &Address,
        confirmed_only: bool,
    ) -> Result<Vec<(bitcoin::OutPoint, bitcoin::TxOut)>, Error> {
        let spk = address.script_pubkey();
        let history: Vec<_> = self.inner.script_get_history(spk.as_script())?;

        let txs = self
            .inner
            .batch_transaction_get(&history.iter().map(|h| h.tx_hash).collect::<Vec<_>>())?;

        Ok(Self::extract_address_utxos(
            txs,
            &history,
            &spk,
            confirmed_only,
        ))
    }

    fn extract_address_utxos(
        txs: Vec<Transaction>,
        history: &[GetHistoryRes],
        spk: &ScriptBuf,
        confirmed_only: bool,
    ) -> Vec<(bitcoin::OutPoint, bitcoin::TxOut)> {
        let tx_is_confirmed_map: HashMap<_, _> =
            history.iter().map(|h| (h.tx_hash, h.height > 0)).collect();

        let mut spent_outputs = HashSet::new();
        for tx in &txs {
            for input in &tx.input {
                let outpoint = input.previous_output;
                let spending_tx_hash = tx.compute_txid();

                if tx_is_confirmed_map
                    .get(&spending_tx_hash)
                    .copied()
                    .unwrap_or(false)
                {
                    spent_outputs.insert(outpoint);
                }
            }
        }

        // Convert to the needed output format without cloning
        let mut result = Vec::new();
        for tx in txs.into_iter() {
            let txid = tx.compute_txid();
            if confirmed_only && !tx_is_confirmed_map.get(&txid).copied().unwrap_or(false) {
                continue;
            }
            for (vout, output) in tx.output.into_iter().enumerate() {
                if output.script_pubkey == *spk {
                    let outpoint = bitcoin::OutPoint::new(txid, vout as u32);
                    if !spent_outputs.contains(&outpoint) {
                        result.push((outpoint, output));
                    }
                }
            }
        }

        result
    }
}

#[macros::async_trait]
impl BitcoinClient for ElectrumBitcoinClient {
    async fn get_address_balance(&self, address: &Address) -> Result<(u64, i64), Error> {
        let spk = address.script_pubkey();
        let script_balance = self.inner.script_get_balance(spk.as_script())?;
        Ok((script_balance.confirmed, script_balance.unconfirmed))
    }

    async fn get_address_utxos(
        &self,
        address: &Address,
    ) -> Result<Vec<(bitcoin::OutPoint, bitcoin::TxOut)>, Error> {
        self.address_utxos(address, false)
    }

    async fn get_confirmed_address_utxos(
        &self,
        address: &Address,
    ) -> Result<Vec<(bitcoin::OutPoint, bitcoin::TxOut)>, Error> {
        self.address_utxos(address, true)
    }

    async fn get_tx(&self, txid: Txid) -> Result<Transaction, Error> {
        let raw_tx = self.inner.transaction_get_raw(&txid)?;
        Ok(bitcoin::consensus::deserialize(&raw_tx)?)
    }

    async fn broadcast_tx(&self, signed_tx: &Transaction) -> Result<Txid, Error> {
        Ok(self.inner.transaction_broadcast(signed_tx)?)
    }

    async fn get_tip_height(&self) -> Result<u32, Error> {
        tip_height(&self.inner)
    }

    async fn get_output_status(
        &self,
        outpoint: &bitcoin::OutPoint,
        script_pubkey: &bitcoin::Script,
    ) -> Result<Option<OutputStatus>, Error> {
        let history = self.inner.script_get_history(script_pubkey)?;
        let Some(block_height) = history_height(&history, &outpoint.txid) else {
            return Ok(None);
        };
        let txs = self
            .inner
            .batch_transaction_get(&history.iter().map(|h| h.tx_hash).collect::<Vec<_>>())?;
        let spend = txs
            .iter()
            .find(|tx| {
                tx.input
                    .iter()
                    .any(|input| input.previous_output == *outpoint)
            })
            .map(|tx| spend_state(&history, &tx.compute_txid()))
            .unwrap_or(OutputSpend::Unspent);
        Ok(Some(OutputStatus {
            block_height,
            spend,
        }))
    }

    fn network(&self) -> BitcoinChain {
        self.network
    }
}

/// The raw subscription, not `block_headers_subscribe`: that one parses the
/// header as a Bitcoin header, and an Elements header (dynamic federation
/// fields, no nonce) fails that parse with "data not consumed entirely".
/// Only the height is needed here, on either chain.
fn tip_height(client: &electrum_client::Client) -> Result<u32, Error> {
    let header = client.block_headers_subscribe_raw()?;
    u32::try_from(header.height).map_err(|_| {
        Error::Generic(format!(
            "Electrum tip height {} overflows u32",
            header.height
        ))
    })
}

/// How a spend found in the history stands: confirmed if the history gives
/// its transaction a block height.
fn spend_state(history: &[GetHistoryRes], spending_txid: &Txid) -> OutputSpend {
    match history_height(history, spending_txid) {
        Some(Some(_)) => OutputSpend::SpentConfirmed,
        _ => OutputSpend::SpentUnconfirmed,
    }
}

/// Electrum reports a transaction's inclusion through the history of a script
/// it touches: `height > 0` is the block, `0` is the mempool and `-1` is the
/// mempool with unconfirmed parents. `None` when the history does not list it.
fn history_height(history: &[GetHistoryRes], txid: &Txid) -> Option<Option<u32>> {
    history
        .iter()
        .find(|entry| entry.tx_hash == *txid)
        .map(|entry| {
            u32::try_from(entry.height)
                .ok()
                .filter(|height| *height > 0)
        })
}

pub struct ElectrumLiquidClient {
    inner: electrum_client::Client,
    network: LiquidChain,
}

impl ElectrumLiquidClient {
    pub fn default(network: LiquidChain, regtest_url: Option<&str>) -> Result<Self, Error> {
        match network {
            LiquidChain::Liquid => Self::new(
                network,
                DEFAULT_LIQUID_MAINNET_NODE,
                true,
                true,
                DEFAULT_ELECTRUM_TIMEOUT,
            ),
            LiquidChain::LiquidTestnet => Self::new(
                network,
                DEFAULT_LIQUID_TESTNET_NODE,
                true,
                true,
                DEFAULT_ELECTRUM_TIMEOUT,
            ),
            LiquidChain::LiquidRegtest => Self::new(
                network,
                regtest_url.unwrap_or(DEFAULT_LIQUID_REGTEST_NODE),
                false,
                false,
                DEFAULT_ELECTRUM_TIMEOUT,
            ),
        }
    }

    pub fn new(
        network: LiquidChain,
        electrum_url: &str,
        tls: bool,
        validate_domain: bool,
        timeout: u8,
    ) -> Result<Self, Error> {
        let electrum_url = match tls {
            true => ElectrumUrl::Tls(electrum_url.into(), validate_domain),
            false => ElectrumUrl::Plaintext(electrum_url.into()),
        };
        Ok(Self {
            inner: electrum_url.build_client(timeout)?,
            network,
        })
    }
}

#[macros::async_trait]
impl LiquidClient for ElectrumLiquidClient {
    async fn get_address_utxos(
        &self,
        address: &elements::Address,
    ) -> Result<Vec<(elements::OutPoint, elements::TxOut)>, Error> {
        let script = address.to_unconfidential().script_pubkey();
        let history = self
            .inner
            .script_get_history(bitcoin::Script::from_bytes(script.as_bytes()))?;
        let mut transactions = Vec::with_capacity(history.len());

        for entry in history {
            let raw_tx = self.inner.transaction_get_raw(&entry.tx_hash)?;
            transactions.push(elements::encode::deserialize::<elements::Transaction>(
                &raw_tx,
            )?);
        }

        let spent_outputs = transactions
            .iter()
            .flat_map(|tx| tx.input.iter().map(|input| input.previous_output))
            .collect::<HashSet<_>>();
        let mut outputs = Vec::new();

        for tx in transactions {
            let txid = tx.txid();
            for (vout, output) in tx.output.into_iter().enumerate() {
                let outpoint = elements::OutPoint::new(txid, vout as u32);
                if output.script_pubkey == script && !spent_outputs.contains(&outpoint) {
                    outputs.push((outpoint, output));
                }
            }
        }

        Ok(outputs)
    }

    async fn get_genesis_hash(&self) -> Result<elements::BlockHash, Error> {
        let response = self.inner.block_header_raw(0)?;
        let block_header = elements::BlockHeader::consensus_decode(&*response)?;
        Ok(block_header.block_hash())
    }

    async fn get_tx(&self, txid: elements::Txid) -> Result<elements::Transaction, Error> {
        let bitcoin_txid = bitcoin::Txid::from_byte_array(txid.to_byte_array());
        let raw_tx = self.inner.transaction_get_raw(&bitcoin_txid)?;
        Ok(elements::encode::deserialize(&raw_tx)?)
    }

    async fn broadcast_tx(&self, signed_tx: &elements::Transaction) -> Result<String, Error> {
        let serialized = serialize(signed_tx);
        Ok(self
            .inner
            .transaction_broadcast_raw(&serialized)?
            .to_string())
    }

    async fn get_tip_height(&self) -> Result<u32, Error> {
        tip_height(&self.inner)
    }

    async fn get_output_status(
        &self,
        outpoint: &elements::OutPoint,
        script_pubkey: &elements::Script,
    ) -> Result<Option<OutputStatus>, Error> {
        let history = self
            .inner
            .script_get_history(bitcoin::Script::from_bytes(script_pubkey.as_bytes()))?;
        let txid = Txid::from_byte_array(outpoint.txid.to_byte_array());
        let Some(block_height) = history_height(&history, &txid) else {
            return Ok(None);
        };
        let mut spend = OutputSpend::Unspent;
        for entry in &history {
            let raw_tx = self.inner.transaction_get_raw(&entry.tx_hash)?;
            let tx = elements::encode::deserialize::<elements::Transaction>(&raw_tx)?;
            if tx
                .input
                .iter()
                .any(|input| input.previous_output == *outpoint)
            {
                spend = spend_state(&history, &entry.tx_hash);
                break;
            }
        }
        Ok(Some(OutputStatus {
            block_height,
            spend,
        }))
    }

    fn network(&self) -> LiquidChain {
        self.network
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::network::BitcoinChain::BitcoinTestnet;
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    use crate::util::live_test::{live, LIVE_API_TIMEOUT};
    use bitcoin::absolute::LockTime;
    use bitcoin::blockdata::transaction::Transaction;
    use bitcoin::transaction::Version;
    use bitcoin::{Amount, OutPoint, ScriptBuf, TxIn, TxOut};
    use electrum_client::ElectrumApi;
    use electrum_client::GetHistoryRes;

    /// Mutinynet has no public Electrum server. Refusing beats silently
    /// pointing at a vanilla-signet server, which serves a different chain.
    #[test]
    fn signet_has_no_default_electrum_server() {
        assert!(ElectrumBitcoinClient::default(BitcoinChain::BitcoinSignet, None).is_err());
    }

    /// The default mainnet servers still speak a protocol this crate can use.
    ///
    /// Live, so it skips rather than fails when a server is simply not there —
    /// see [`live`] for why those two outcomes are not the same thing. It is
    /// the reachability of *our defaults* that is under test, so it goes
    /// through `default` rather than naming the hosts a second time.
    ///
    /// `default` already bounds this with [`DEFAULT_ELECTRUM_TIMEOUT`] — the
    /// whole connect, across every address the name resolves to, and then each
    /// read and write — so a dead host fails fast here without the test
    /// arranging a bound of its own. That holds only while the constant stays
    /// inside the live budget, which is what the assertion below pins.
    ///
    /// Native-only, like every other live test in this crate: the reasons are
    /// in `swaps::boltz`'s test module, and `electrum_client` has no wasm
    /// backend to run against in any case.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[test]
    fn test_electrum_default_clients() {
        const _: () = assert!(
            DEFAULT_ELECTRUM_TIMEOUT as u64 <= LIVE_API_TIMEOUT.as_secs(),
            "a default Electrum timeout above the live budget would let this \
             test hang on a dead host instead of skipping"
        );

        // Two independent halves rather than an early return: a Bitcoin server
        // having a bad minute must not take the Liquid check down with it.
        if let Some(client) = live(
            ElectrumBitcoinClient::default(BitcoinChain::Bitcoin, None),
            DEFAULT_MAINNET_NODE,
            "ElectrumBitcoinClient::default",
        ) {
            live(
                client.inner.ping().map_err(Error::from),
                DEFAULT_MAINNET_NODE,
                "bitcoin ping",
            );
        }

        if let Some(client) = live(
            ElectrumLiquidClient::default(LiquidChain::Liquid, None),
            DEFAULT_LIQUID_MAINNET_NODE,
            "ElectrumLiquidClient::default",
        ) {
            live(
                client.inner.ping().map_err(Error::from),
                DEFAULT_LIQUID_MAINNET_NODE,
                "liquid ping",
            );
        }
    }

    #[test]
    #[ignore]
    fn test_blockstream_electrum() {
        let electrum_client = ElectrumBitcoinClient::default(BitcoinTestnet, None).unwrap();
        assert!(electrum_client.inner.ping().is_ok());

        let electrum_client =
            ElectrumLiquidClient::default(LiquidChain::LiquidTestnet, None).unwrap();
        assert!(electrum_client.inner.ping().is_ok());
    }
    #[test]
    #[ignore]
    fn test_raw_electrum_calls() {
        let electrum_client = ElectrumLiquidClient::default(LiquidChain::Liquid, None).unwrap();
        let numblocks = "blockchain.numblocks.subscribe";
        let blockheight = electrum_client.inner.raw_call(numblocks, []).unwrap();
        println!("blockheight: {blockheight}");
    }

    /// Electrum's history heights: positive is a block, zero and negative are
    /// the mempool, and an absent entry means the server never saw the tx.
    #[test]
    fn history_height_maps_electrum_conventions() {
        let txid = |byte: u8| {
            Txid::from_raw_hash(
                <bitcoin::hashes::sha256d::Hash as bitcoin::hashes::Hash>::from_byte_array(
                    [byte; 32],
                ),
            )
        };
        let history = vec![
            GetHistoryRes {
                height: 120,
                tx_hash: txid(1),
                fee: None,
            },
            GetHistoryRes {
                height: 0,
                tx_hash: txid(2),
                fee: None,
            },
            GetHistoryRes {
                height: -1,
                tx_hash: txid(3),
                fee: None,
            },
        ];
        assert_eq!(history_height(&history, &txid(1)), Some(Some(120)));
        assert_eq!(history_height(&history, &txid(2)), Some(None));
        assert_eq!(history_height(&history, &txid(3)), Some(None));
        assert_eq!(history_height(&history, &txid(4)), None);
    }

    #[test]
    fn test_extract_address_utxos() {
        let our_script = ScriptBuf::from_hex("aaaa").unwrap();
        let other_script = ScriptBuf::from_hex("bbbb").unwrap();

        // Pending tx with unspent output
        let tx1 = Transaction {
            version: Version(1),
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(1000),
                script_pubkey: our_script.clone(),
            }],
        };

        let tx1_id = tx1.compute_txid();

        // Confirmed tx with unspent output
        let tx2 = Transaction {
            version: Version(1),
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(2000),
                script_pubkey: our_script.clone(),
            }],
        };

        let tx2_id = tx2.compute_txid();

        // Confirmed tx with unconfirmed spend
        let tx3 = Transaction {
            version: Version(1),
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(5000),
                script_pubkey: our_script.clone(),
            }],
        };

        let tx3_id = tx3.compute_txid();

        // Confirmed tx with confirmed spend
        let tx4 = Transaction {
            version: Version(1),
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(4500),
                script_pubkey: our_script.clone(),
            }],
        };

        let tx4_id = tx4.compute_txid();

        // Confirmed spending tx for tx4's output
        let spending_tx = Transaction {
            version: Version(1),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(tx4_id, 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(1500),
                script_pubkey: other_script.clone(),
            }],
        };

        let spending_tx_id = spending_tx.compute_txid();

        // Pending spending tx for tx3's output
        let pending_spending_tx = Transaction {
            version: Version(1),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(tx3_id, 0),
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(500),
                script_pubkey: other_script.clone(),
            }],
        };

        let pending_spending_tx_id = pending_spending_tx.compute_txid();

        // Transaction history
        let history = vec![
            GetHistoryRes {
                tx_hash: tx1_id,
                height: 0, // Pending
                fee: None,
            },
            GetHistoryRes {
                tx_hash: tx2_id,
                height: 100, // Confirmed
                fee: None,
            },
            GetHistoryRes {
                tx_hash: tx3_id,
                height: 101, // Confirmed
                fee: None,
            },
            GetHistoryRes {
                tx_hash: tx4_id,
                height: 102, // Confirmed
                fee: None,
            },
            GetHistoryRes {
                tx_hash: spending_tx_id,
                height: 103, // Confirmed
                fee: None,
            },
            GetHistoryRes {
                tx_hash: pending_spending_tx_id,
                height: 0, // Pending
                fee: None,
            },
        ];

        let txs = vec![tx1, tx2, tx3, tx4, spending_tx, pending_spending_tx];

        let confirmed_pairs =
            ElectrumBitcoinClient::extract_address_utxos(txs.clone(), &history, &our_script, true);

        assert_eq!(confirmed_pairs.len(), 2);
        assert!(confirmed_pairs
            .iter()
            .all(|(outpoint, _)| outpoint.txid == tx2_id || outpoint.txid == tx3_id));

        let utxo_pairs =
            ElectrumBitcoinClient::extract_address_utxos(txs, &history, &our_script, false);

        assert_eq!(utxo_pairs.len(), 3);

        // Pending tx with unspent output
        assert!(utxo_pairs
            .iter()
            .any(|(outpoint, _)| outpoint.txid == tx1_id));

        // Confirmed tx with unspent output
        assert!(utxo_pairs
            .iter()
            .any(|(outpoint, _)| outpoint.txid == tx2_id));

        // Confirmed tx with unconfirmed spend
        assert!(utxo_pairs
            .iter()
            .any(|(outpoint, _)| outpoint.txid == tx3_id));
    }
}
