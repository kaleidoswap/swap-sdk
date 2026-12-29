//! The maker and the chain steps, behind the two seams tests replace.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use bitcoin::secp256k1::{schnorr, PublicKey};
use secp256k1_musig::musig;

use crate::error::Error;
use crate::network::esplora::{EsploraBitcoinClient, EsploraLiquidClient, DEFAULT_SIGNET_NODE};
use crate::network::{BitcoinChain, Chain as ChainKind, Currency, LiquidChain, Network};
use crate::partner::MakerAttribution;
use crate::swaps::boltz::{
    BoltzApiClientV2, CreateReverseRequest, CreateReverseResponse, CreateSubmarineRequest,
    CreateSubmarineResponse, GetReversePairsResponse, GetSubmarinePairsResponse,
};
use crate::swaps::signing::{MusigSession, SpendSigner};
use crate::swaps::{BtcLikeTransaction, ChainClient, SpendParams, SwapScript, TransactionOptions};
use crate::util::fees::Fee;
use crate::util::secrets::Preimage;

use super::asset::{Asset, Layer};
use super::quote::Protocol;
use super::record::{CreateResponse, LockupOutputs, LockupSpender, SignedTx, SwapRecord};
use super::signer::signer_error;
use super::swap::{pays_only, refund_timelock_matured, Swap};

/// The maker, as this layer needs it. Implemented by [`BoltzApiClientV2`];
/// tests implement it in memory.
#[macros::async_trait]
pub trait MakerApi: Send + Sync {
    async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error>;
    async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error>;
    async fn create_reverse(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error>;
    async fn create_submarine(
        &self,
        req: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error>;
    async fn swap_status(&self, id: &str) -> Result<String, Error>;
    /// What the maker last answered in
    /// [`ATTRIBUTION_HEADER`](crate::partner::ATTRIBUTION_HEADER). `None`
    /// by default, for a maker seam that does not track it.
    fn last_attribution(&self) -> Option<MakerAttribution> {
        None
    }
}

#[macros::async_trait]
impl MakerApi for BoltzApiClientV2 {
    async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
        self.get_reverse_pairs().await
    }
    async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
        self.get_submarine_pairs().await
    }
    async fn create_reverse(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error> {
        self.post_reverse_req(req).await
    }
    async fn create_submarine(
        &self,
        req: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error> {
        self.post_swap_req(req).await
    }
    async fn swap_status(&self, id: &str) -> Result<String, Error> {
        Ok(self.get_swap(id).await?.status)
    }
    fn last_attribution(&self) -> Option<MakerAttribution> {
        BoltzApiClientV2::last_attribution(self)
    }
}

/// One attempt to build a claim.
pub struct ClaimAttempt<'a> {
    pub fee_sat_per_vb: f64,
    pub(super) preimage_out: std::sync::atomic::AtomicBool,
    /// The swap that records that its preimage is leaving.
    pub(super) swap: Option<&'a Swap>,
}

impl ClaimAttempt<'_> {
    /// Whether the preimage may have left this device, now or on an earlier
    /// attempt. Holding a claim back near the timeout then protects nothing.
    pub fn preimage_out(&self) -> bool {
        self.preimage_out.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// To be called right before the preimage is sent anywhere, and to stop
    /// it when it fails: the record says so before it happens.
    pub async fn before_reveal(&self) -> Result<(), Error> {
        if let Some(swap) = self.swap {
            swap.persist(|r| {
                r.state.claim_started = true;
                r.state.claim_fee_rate.get_or_insert(self.fee_sat_per_vb);
            })
            .await
            .map_err(signer_error)?;
        }
        self.preimage_out
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

/// Tells the attempt that the preimage is about to leave: a claim asks for a
/// nonce only to send it to the maker along with the preimage.
struct ClaimSigner<'a> {
    signer: &'a dyn SpendSigner,
    attempt: &'a ClaimAttempt<'a>,
}

#[macros::async_trait]
impl SpendSigner for ClaimSigner<'_> {
    fn public_key(&self) -> PublicKey {
        self.signer.public_key()
    }
    async fn sign_schnorr(&self, sighash: [u8; 32]) -> Result<schnorr::Signature, Error> {
        self.signer.sign_schnorr(sighash).await
    }
    async fn musig_nonce(&self, session: &MusigSession) -> Result<musig::PublicNonce, Error> {
        let nonce = self.signer.musig_nonce(session).await?;
        self.attempt.before_reveal().await?;
        Ok(nonce)
    }
    async fn musig_partial_sign(
        &self,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, Error> {
        self.signer
            .musig_partial_sign(session, our_nonce, their_nonce)
            .await
    }
}

/// The on-chain steps, as a seam. [`DefaultFlows`] builds and broadcasts
/// through [`SwapScript`]; tests replace it so nothing here needs a chain.
#[macros::async_trait]
pub trait SwapFlows: Send + Sync {
    /// Checks the maker's create response against what we asked for and
    /// against our own key: the lockup tree and address, the hashlock
    /// against `preimage`, and for a reverse swap the invoice's payment hash
    /// and network. Runs before anything is persisted or funded.
    fn verify_lockup(
        &self,
        record: &SwapRecord,
        pubkey: &PublicKey,
        preimage: &Preimage,
    ) -> Result<(), Error>;
    /// Fee rates in sat/vB by confirmation target in blocks, from the
    /// trusted chain client of the chain the swap's lockup lives on.
    async fn fee_estimates(&self, record: &SwapRecord) -> Result<BTreeMap<u32, f64>, Error>;
    /// Builds the claim of a reverse swap's lockup to its destination as
    /// `attempt` says and has `signer` sign it. Broadcasts nothing: the
    /// caller saves it first.
    async fn sign_claim(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        preimage: &Preimage,
        attempt: &ClaimAttempt<'_>,
    ) -> Result<SignedTx, Error>;
    /// Builds the refund of a submarine swap's lockup to its refund address
    /// at `fee_sat_per_vb` and has `signer` sign it. Broadcasts nothing: the
    /// caller saves it first.
    async fn sign_refund(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        fee_sat_per_vb: f64,
    ) -> Result<SignedTx, Error>;
    /// Broadcasts a transaction `sign_claim` or `sign_refund` produced.
    async fn broadcast(&self, record: &SwapRecord, tx: &SignedTx) -> Result<(), Error>;
    /// Whether the chain client has `tx`, in the mempool or in a block.
    async fn tx_seen(&self, record: &SwapRecord, tx: &SignedTx) -> Result<bool, Error>;
    /// The transaction that spends the swap's lockup, when the chain has
    /// one, and whether it pays this swap's own output: the destination of a
    /// claim, the refund address of a refund.
    async fn lockup_spender(&self, record: &SwapRecord) -> Result<Option<LockupSpender>, Error>;
    /// Whether anything is left at the swap's lockup address, which can hold
    /// more than one deposit, and whether another party took any of it.
    async fn lockup_outputs(&self, record: &SwapRecord) -> Result<LockupOutputs, Error>;
    /// The tip of the chain the swap's lockup lives on, from the trusted
    /// chain client, never the maker's `/chain/heights`.
    async fn lockup_tip_height(&self, record: &SwapRecord) -> Result<u32, Error>;
    /// Whether `txid`, a claim or refund this layer broadcast, is in a block.
    async fn tx_confirmed(&self, record: &SwapRecord, txid: &str) -> Result<bool, Error>;
    /// Whether an unspent output pays the swap's lockup address. This, not
    /// whether a status poll happened to see the funding, decides that an
    /// expired submarine swap has something to refund.
    async fn lockup_unspent(&self, record: &SwapRecord) -> Result<bool, Error>;
}

/// The default chain endpoints per network. Signet settles on Mutinynet, so
/// chain access must too. Blockstream's liquidtestnet Esplora rate-limits
/// UTXO lookups; `liquid.network` serves the same chain.
pub(super) fn default_chain_urls(network: Network) -> Option<(&'static str, &'static str)> {
    match network {
        Network::Signet => Some((
            DEFAULT_SIGNET_NODE,
            "https://liquid.network/liquidtestnet/api",
        )),
        Network::Regtest => Some(("http://localhost:3002", "http://localhost:3003")),
        _ => None,
    }
}

/// [`SwapFlows`] over [`SwapScript`] and Esplora chain access.
pub struct DefaultFlows {
    api: Arc<BoltzApiClientV2>,
    chain: ChainClient,
    bitcoin: EsploraBitcoinClient,
    liquid: EsploraLiquidClient,
}

impl DefaultFlows {
    pub fn new(
        api: Arc<BoltzApiClientV2>,
        bitcoin: EsploraBitcoinClient,
        liquid: EsploraLiquidClient,
    ) -> Self {
        Self {
            api,
            chain: ChainClient::new()
                .with_bitcoin(bitcoin.clone())
                .with_liquid(liquid.clone()),
            bitcoin,
            liquid,
        }
    }

    pub(super) fn chain_kind(record: &SwapRecord) -> ChainKind {
        let on_chain = match record.protocol {
            Protocol::BoltzReverse => &record.to_asset,
            _ => &record.from_asset,
        };
        match on_chain.layer() {
            Layer::Liquid => ChainKind::Liquid(LiquidChain::from(record.network)),
            _ => ChainKind::Bitcoin(BitcoinChain::from(record.network)),
        }
    }

    fn script(record: &SwapRecord, pubkey: &PublicKey) -> Result<SwapScript, Error> {
        let pubkey = bitcoin::PublicKey::new(*pubkey);
        match &record.state.response {
            CreateResponse::BoltzReverse(r) => {
                SwapScript::reverse_from_swap_resp(Self::chain_kind(record), r, pubkey)
            }
            CreateResponse::BoltzSubmarine(r) => {
                SwapScript::submarine_from_swap_resp(Self::chain_kind(record), r, pubkey)
            }
        }
    }

    fn signed(tx: &BtcLikeTransaction) -> SignedTx {
        match tx {
            BtcLikeTransaction::Bitcoin(tx) => SignedTx {
                txid: tx.compute_txid().to_string(),
                hex: bitcoin::consensus::encode::serialize_hex(tx),
            },
            BtcLikeTransaction::Liquid(tx) => SignedTx {
                txid: tx.txid().to_string(),
                hex: elements::encode::serialize_hex(tx),
            },
        }
    }

    fn swap_auth(record: &SwapRecord) -> Option<String> {
        match &record.state.response {
            CreateResponse::BoltzReverse(r) => r.swap_auth.clone(),
            CreateResponse::BoltzSubmarine(r) => r.swap_auth.clone(),
        }
    }

    /// Whether a refund may take the script path after the cooperative one
    /// failed with `cooperative_error`. Before the timelock matures a
    /// script-path refund cannot confirm, and once saved it would be
    /// rebroadcast in place of a cooperative one; the answer then is a
    /// retryable error, so the next attempt asks the maker again.
    pub(super) async fn script_refund_open(
        &self,
        record: &SwapRecord,
        cooperative_error: &Error,
    ) -> Result<(), Error> {
        let CreateResponse::BoltzSubmarine(r) = &record.state.response else {
            return Ok(());
        };
        let tip = u64::from(self.lockup_tip_height(record).await?);
        if refund_timelock_matured(tip, r.timeout_block_height) {
            return Ok(());
        }
        Err(Error::Locktime(format!(
            "cooperative refund failed ({cooperative_error}); the script path opens at height {}, the chain is at {tip}",
            r.timeout_block_height
        )))
    }

    fn params<'a>(
        &'a self,
        record: &SwapRecord,
        output_address: String,
        fee_sat_per_vb: f64,
        cooperative: bool,
    ) -> SpendParams<'a> {
        let mut options = TransactionOptions::default().with_cooperative(cooperative);
        if let Some(auth) = Self::swap_auth(record) {
            options = options.with_swap_auth(auth);
        }
        SpendParams {
            output_address,
            fee: Fee::Relative(fee_sat_per_vb),
            swap_id: record.id.clone(),
            chain_client: &self.chain,
            boltz_api: &self.api,
            options: Some(options),
        }
    }

    /// The transactions that spend the lockup, each with whether it pays this
    /// swap's own output.
    async fn lockup_spends(
        &self,
        record: &SwapRecord,
    ) -> Result<Vec<(crate::network::esplora::AddressSpend, bool)>, Error> {
        let lockup = match &record.state.response {
            CreateResponse::BoltzReverse(r) => r.lockup_address.as_str(),
            CreateResponse::BoltzSubmarine(r) => r.address.as_str(),
        };
        let payout = match record.protocol {
            Protocol::BoltzReverse => Some(record.state.destination.as_str()),
            _ => record.state.refund_address.as_deref(),
        };
        let bad = |what: &str, e: &dyn fmt::Display| Error::Generic(format!("{what}: {e}"));
        let (spends, payout_script) = match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                let parse = |a: &str| {
                    a.parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
                        .map(|a| a.assume_checked())
                        .map_err(|e| bad(a, &e))
                };
                let script = payout
                    .map(|a| parse(a).map(|a| a.script_pubkey().to_hex_string()))
                    .transpose()?;
                (
                    self.bitcoin.spends_of_address(&parse(lockup)?).await?,
                    script,
                )
            }
            ChainKind::Liquid(_) => {
                use elements::hex::DisplayHex;
                let parse = |a: &str| a.parse::<elements::Address>().map_err(|e| bad(a, &e));
                let script = payout
                    .map(|a| parse(a).map(|a| a.script_pubkey().as_bytes().to_lower_hex_string()))
                    .transpose()?;
                (
                    self.liquid.spends_of_address(&parse(lockup)?).await?,
                    script,
                )
            }
        };
        let pays = |spend: &crate::network::esplora::AddressSpend| {
            payout_script
                .as_ref()
                .is_some_and(|script| pays_only(&spend.output_scripts, script))
        };
        Ok(spends
            .into_iter()
            .map(|spend| {
                let pays = pays(&spend);
                (spend, pays)
            })
            .collect())
    }

    /// The outputs at the lockup address no confirmed transaction spends, as
    /// txid and index.
    async fn lockup_utxos(&self, record: &SwapRecord) -> Result<Vec<(String, u32)>, Error> {
        let missing = |chain: &str| Error::Generic(format!("no {chain} chain client configured"));
        let address = match &record.state.response {
            CreateResponse::BoltzReverse(r) => r.lockup_address.as_str(),
            CreateResponse::BoltzSubmarine(r) => r.address.as_str(),
        };
        let bad_address =
            |e: &dyn fmt::Display| Error::Generic(format!("lockup address {address}: {e}"));
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                // `verify_lockup` rebuilt this address from our own key
                // before the record was persisted.
                let address = address
                    .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
                    .map_err(|e| bad_address(&e))?
                    .assume_checked();
                let client = self
                    .chain
                    .bitcoin_client()
                    .ok_or_else(|| missing("Bitcoin"))?;
                let utxos = client.get_address_utxos(&address).await?;
                Ok(utxos
                    .into_iter()
                    .map(|(o, _)| (o.txid.to_string(), o.vout))
                    .collect())
            }
            ChainKind::Liquid(_) => {
                let address: elements::Address = address.parse().map_err(|e| bad_address(&e))?;
                let client = self
                    .chain
                    .liquid_client()
                    .ok_or_else(|| missing("Liquid"))?;
                let utxos = client.get_address_utxos(&address).await?;
                Ok(utxos
                    .into_iter()
                    .map(|(o, _)| (o.txid.to_string(), o.vout))
                    .collect())
            }
        }
    }
}

#[macros::async_trait]
impl SwapFlows for DefaultFlows {
    fn verify_lockup(
        &self,
        record: &SwapRecord,
        pubkey: &PublicKey,
        preimage: &Preimage,
    ) -> Result<(), Error> {
        Self::script(record, pubkey)?;
        let pubkey = bitcoin::PublicKey::new(*pubkey);
        let chain = Self::chain_kind(record);
        let on_chain = match record.protocol {
            Protocol::BoltzReverse => &record.to_asset,
            _ => &record.from_asset,
        };
        let currency = Some(match on_chain {
            Asset::BtcLiquid => Currency::LBtc,
            _ => Currency::Btc,
        });
        match &record.state.response {
            CreateResponse::BoltzReverse(r) => {
                // The invoice is paid from Lightning on this network; the
                // HTLC lives on the destination chain.
                let source = ChainKind::Bitcoin(BitcoinChain::from(record.network));
                r.validate_with_source_and_asset_context(
                    preimage, &pubkey, source, chain, currency, None,
                )
            }
            CreateResponse::BoltzSubmarine(r) => r.validate_with_currency_and_asset_context(
                &record.state.destination,
                &pubkey,
                chain,
                currency,
                None,
            ),
        }
    }

    async fn fee_estimates(&self, record: &SwapRecord) -> Result<BTreeMap<u32, f64>, Error> {
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => self.bitcoin.fee_estimates().await,
            ChainKind::Liquid(_) => self.liquid.fee_estimates().await,
        }
    }

    async fn sign_claim(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        preimage: &Preimage,
        attempt: &ClaimAttempt<'_>,
    ) -> Result<SignedTx, Error> {
        let script = Self::script(record, &signer.public_key())?;
        let signer = &ClaimSigner { signer, attempt };
        let params = |cooperative| {
            let mut params = self.params(
                record,
                record.state.destination.clone(),
                attempt.fee_sat_per_vb,
                cooperative,
            );
            if attempt.preimage_out() {
                params.options = params.options.map(TransactionOptions::with_preimage_out);
            }
            params
        };
        // Cooperative first. The script path needs nothing from the maker and
        // is always available, so any failure of the cooperative claim falls
        // back to it rather than leave a claimable lockup behind.
        let tx = match script
            .construct_claim_with_signer(preimage, params(true), signer)
            .await
        {
            Ok(tx) => tx,
            Err(_) => {
                script
                    .construct_claim_with_signer(preimage, params(false), signer)
                    .await?
            }
        };
        Ok(Self::signed(&tx))
    }

    async fn sign_refund(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        fee_sat_per_vb: f64,
    ) -> Result<SignedTx, Error> {
        let Some(address) = record.state.refund_address.clone() else {
            return Err(Error::Generic(
                "no refund address was recorded for this swap".into(),
            ));
        };
        let script = Self::script(record, &signer.public_key())?;
        // Cooperative first, the maker co-signing so there is no timelock to
        // wait out; when it will not, the script path is always available once
        // the timelock has matured, so fall back to it rather than leave the
        // lockup behind.
        let cooperative_error = match script
            .construct_refund_with_signer(
                self.params(record, address.clone(), fee_sat_per_vb, true),
                signer,
            )
            .await
        {
            Ok(tx) => return Ok(Self::signed(&tx)),
            Err(e) => e,
        };
        log::warn!(
            "Cooperative refund of swap {} failed: {cooperative_error}",
            record.id
        );
        self.script_refund_open(record, &cooperative_error).await?;
        let tx = script
            .construct_refund_with_signer(
                self.params(record, address, fee_sat_per_vb, false),
                signer,
            )
            .await?;
        Ok(Self::signed(&tx))
    }

    async fn broadcast(&self, record: &SwapRecord, tx: &SignedTx) -> Result<(), Error> {
        let tx = BtcLikeTransaction::from_hex(Self::chain_kind(record), &tx.hex)?;
        self.chain.broadcast_tx(&tx).await.map(|_| ())
    }

    async fn tx_seen(&self, record: &SwapRecord, tx: &SignedTx) -> Result<bool, Error> {
        let bad_txid = |e: &dyn fmt::Display| Error::Generic(format!("txid {}: {e}", tx.txid));
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                let txid: bitcoin::Txid = tx.txid.parse().map_err(|e| bad_txid(&e))?;
                self.bitcoin.has_tx(&txid).await
            }
            ChainKind::Liquid(_) => {
                let txid: elements::Txid = tx.txid.parse().map_err(|e| bad_txid(&e))?;
                self.liquid.has_tx(&txid).await
            }
        }
    }

    async fn lockup_spender(&self, record: &SwapRecord) -> Result<Option<LockupSpender>, Error> {
        // Two spends can both be listed while one is still in the mempool;
        // one that pays this swap is the one to report.
        let spends = self.lockup_spends(record).await?;
        let spender = spends
            .iter()
            .find(|(_, pays)| *pays)
            .or_else(|| spends.first());
        Ok(spender.map(|(spend, pays_swap)| LockupSpender {
            txid: spend.txid.clone(),
            pays_swap: *pays_swap,
        }))
    }

    async fn lockup_outputs(&self, record: &SwapRecord) -> Result<LockupOutputs, Error> {
        // Outputs first: one spent in between then counts as spent.
        let outputs = self.lockup_utxos(record).await?;
        let spends = self.lockup_spends(record).await?;
        Ok(LockupOutputs {
            left: outputs.iter().any(|output| {
                !spends
                    .iter()
                    .any(|(spend, _)| spend.inputs.contains(output))
            }),
            taken: spends.iter().any(|(_, pays)| !pays),
        })
    }

    async fn lockup_tip_height(&self, record: &SwapRecord) -> Result<u32, Error> {
        let missing = |chain: &str| Error::Generic(format!("no {chain} chain client configured"));
        match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                self.chain
                    .bitcoin_client()
                    .ok_or_else(|| missing("Bitcoin"))?
                    .get_tip_height()
                    .await
            }
            ChainKind::Liquid(_) => {
                self.chain
                    .liquid_client()
                    .ok_or_else(|| missing("Liquid"))?
                    .get_tip_height()
                    .await
            }
        }
    }

    async fn tx_confirmed(&self, record: &SwapRecord, txid: &str) -> Result<bool, Error> {
        let missing = |chain: &str| Error::Generic(format!("no {chain} chain client configured"));
        let bad_txid = |e: &dyn fmt::Display| Error::Generic(format!("txid {txid}: {e}"));
        // The transaction's first output is in a block exactly when the
        // transaction is.
        let status = match Self::chain_kind(record) {
            ChainKind::Bitcoin(_) => {
                let client = self
                    .chain
                    .bitcoin_client()
                    .ok_or_else(|| missing("Bitcoin"))?;
                let txid: bitcoin::Txid = txid.parse().map_err(|e| bad_txid(&e))?;
                let tx = client.get_tx(txid).await?;
                let out = tx
                    .output
                    .first()
                    .ok_or_else(|| Error::Generic(format!("{txid} has no outputs")))?;
                client
                    .get_output_status(&bitcoin::OutPoint::new(txid, 0), &out.script_pubkey)
                    .await?
            }
            ChainKind::Liquid(_) => {
                let client = self
                    .chain
                    .liquid_client()
                    .ok_or_else(|| missing("Liquid"))?;
                let txid: elements::Txid = txid.parse().map_err(|e| bad_txid(&e))?;
                let tx = client.get_tx(txid).await?;
                let out = tx
                    .output
                    .first()
                    .ok_or_else(|| Error::Generic(format!("{txid} has no outputs")))?;
                client
                    .get_output_status(&elements::OutPoint::new(txid, 0), &out.script_pubkey)
                    .await?
            }
        };
        Ok(status.is_some_and(|s| s.block_height.is_some()))
    }

    async fn lockup_unspent(&self, record: &SwapRecord) -> Result<bool, Error> {
        Ok(!self.lockup_utxos(record).await?.is_empty())
    }
}
