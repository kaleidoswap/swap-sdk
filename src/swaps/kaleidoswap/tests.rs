//! The maker answers from a script of statuses, the chain steps are

//! recorded, nothing touches a network.

use super::*;
use crate::error::Error;
use crate::network::esplora::{EsploraBitcoinClient, EsploraLiquidClient};
use crate::network::{BitcoinChain, Chain as ChainKind, LiquidChain, Network};
use crate::swaps::boltz::{
    BoltzApiClientV2, CreateReverseRequest, CreateReverseResponse, CreateSubmarineRequest,
    CreateSubmarineResponse, GetReversePairsResponse, GetSubmarinePairsResponse, ReversePair,
    SubmarinePair,
};
use crate::swaps::signing;
use crate::swaps::signing::{KeypairSigner, MusigNonces, MusigSession, SpendSigner};
use crate::swaps::SwapScript;
use crate::util::secrets::{Preimage, SwapMasterKey};
use crate::util::unix_now;
use bitcoin::secp256k1::{schnorr, Keypair, PublicKey, Secp256k1, SecretKey};
use secp256k1_musig::musig;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod regtest_nodes;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod sim;

// Hold invoices the signet maker issued (50 000 sat) and a regtest one
// from lightning-invoice; only amount and prefix matter here.
const INVOICE_SIGNET_50K: &str = "lntbs500u1p4t29lqdp8ddskcetfv3hhxampwqs8yetkv4e8xefqwdmkzuqnp4qwveczq4f9q9pj47ey3wjdt4vlsk76jreecz4srms75z79feew0m7pp5d9567gdr5ay9yvy38m0lmcz0g4ny2k9m7gu02t5d06d5dxsnx9ussp526y6s8c3x3hhrgusjhtl79jh0x3x022lgywgr2llnqrrxaz3pk6s9qyysgqcqzd8xqrpc8wrms9ewjwqft6a8w585gx2pwmx8vwcm65tvkfq9sr4rp5sul37n947eyzcrdfgmxjxq4z7mwhlrtxmzw7ms8shrl0gu80l49fn7pxtsquc5q2e";
const INVOICE_REGTEST_100K: &str = "lnbcrt1m1p45n5sqdq6wpshjtt5dpex7at8dqs8getnwspp5ehxumnwdehxumnwdehxumnwdehxumnwdehxumnwdehxumnwdehxssp5gfpyysjzgfpyysjzgfpyysjzgfpyysjzgfpyysjzgfpyysjzgfpq9qrsgqcqzysyt5fzeueg687mkcum4we2pm452clxqdy9l4extcqs84ek4nte3s56s6pmwxhmx4zx3d4k6xsftlphw8ed60xerfchczpw8w8avdn92qpftvz36";

/// The maker's reclaim of its own lockup ends a reverse swap. It is not
/// the taker's submarine refund, and `.mempool` is accepted though the
/// maker does not emit it.
#[macros::test_all]
fn a_maker_reclaim_ends_a_reverse_swap_and_leaves_a_submarine_refund_alone() {
    let response: CreateReverseResponse = serde_json::from_value(serde_json::json!({
        "id": "id",
        "swapTree": {
            "claimLeaf": {"output": "00", "version": 196},
            "refundLeaf": {"output": "01", "version": 196},
        },
        "lockupAddress": "bcrt1qlockup",
        "refundPublicKey":
            "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
        "timeoutBlockHeight": 200,
        "onchainAmount": 1,
    }))
    .unwrap();
    let state = SwapState {
        swap_index: 0,
        response: CreateResponse::BoltzReverse(response),
        destination: "dest".into(),
        refund_address: None,
        claim_txid: None,
        refund_txid: None,
        pending_claim: None,
        pending_refund: None,
        claim_started: false,
        funded_seen: true,
        zero_conf_limit: None,
        claim_fee_rate: None,
        preimage_salt: None,
    };
    for status in [
        "transaction.refunded.confirmed",
        "transaction.refunded.mempool",
    ] {
        assert_eq!(
            map_status(Protocol::BoltzReverse, status, &state).phase,
            SwapPhase::Failed,
            "{status}"
        );
        assert_eq!(
            map_status(Protocol::BoltzSubmarine, status, &state).phase,
            SwapPhase::Funded,
            "{status}"
        );
    }
    assert_eq!(
        map_status(Protocol::BoltzReverse, "transaction.refunded", &state).phase,
        SwapPhase::Refunded
    );
    assert_eq!(
        map_status(Protocol::BoltzReverse, "some.future.state", &state).phase,
        SwapPhase::Funded
    );
}

/// A signet invoice for 50 000 sat, signed now, that expires
/// `expires_in` seconds from now (in the past when negative).
fn invoice_expiring_in(expires_in: i64) -> String {
    use bitcoin::hashes::{sha256, Hash};
    let now = unix_now() as i64;
    // Backdate the timestamp rather than shorten the expiry, so an
    // expired invoice still carries a real one.
    let issued = (now + expires_in - 3600).max(0) as u64;
    let key = SecretKey::from_slice(&[0x11; 32]).unwrap();
    lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::Signet)
        .description("test".into())
        .payment_hash(sha256::Hash::hash(&issued.to_be_bytes()))
        .payment_secret(lightning_invoice::PaymentSecret([7; 32]))
        .duration_since_epoch(Duration::from_secs(issued))
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(50_000_000)
        .expiry_time(Duration::from_secs(3600))
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &key))
        .unwrap()
        .to_string()
}

fn fresh_invoice() -> String {
    invoice_expiring_in(3600)
}

fn reverse_card() -> ReversePair {
    serde_json::from_value(serde_json::json!({
        "hash": "rev-hash", "rate": 1.0,
        "limits": {"minimal": 10_000, "maximal": 1_000_000},
        "fees": {"percentage": 0.5, "minerFees": {"lockup": 200, "claim": 100}},
    }))
    .unwrap()
}

fn submarine_card() -> SubmarinePair {
    serde_json::from_value(serde_json::json!({
        "hash": "sub-hash", "rate": 1.0,
        "limits": {"minimal": 10_000, "maximal": 1_000_000, "maximalZeroConf": 100_000},
        "fees": {"percentage": 0.1, "minerFees": 150},
    }))
    .unwrap()
}

#[derive(Default)]
struct FakeMaker {
    statuses: Mutex<Vec<String>>,
    created: Mutex<Vec<serde_json::Value>>,
    reverse_id: Mutex<String>,
    /// Sats the reverse payout falls short of the quoted one.
    reverse_shortfall: Mutex<u64>,
    /// Overrides the submarine lockup amount the maker asks for.
    submarine_expected: Mutex<Option<u64>>,
    /// Overrides the hash the reverse pair card carries.
    reverse_card_hash: Mutex<Option<String>>,
    /// Overrides the fee percentage the reverse pair card carries.
    reverse_percentage: Mutex<Option<f64>>,
    /// The partner fee the reverse pair card carries, as a keyed card does.
    reverse_partner_percentage: Mutex<Option<f64>>,
    /// Swap ids whose status the maker cannot give.
    unknown_ids: Mutex<Vec<String>>,
    /// Whether the submarine create response accepts zero-conf.
    submarine_zero_conf: Mutex<bool>,
    /// Overrides the BIP21 the submarine create response carries.
    submarine_bip21: Mutex<Option<String>>,
}

impl FakeMaker {
    fn script(&self, statuses: &[&str]) {
        *self.statuses.lock().unwrap() = statuses.iter().map(|s| s.to_string()).collect();
    }
}

#[macros::async_trait]
impl MakerApi for FakeMaker {
    async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
        let mut card = reverse_card();
        if let Some(hash) = self.reverse_card_hash.lock().unwrap().clone() {
            card.hash = hash;
        }
        if let Some(percentage) = *self.reverse_percentage.lock().unwrap() {
            card.fees.percentage = percentage;
        }
        card.fees.partner_percentage = *self.reverse_partner_percentage.lock().unwrap();
        Ok(serde_json::from_value(serde_json::json!({
            "BTC": {"L-BTC": card.clone(), "BTC": card}
        }))
        .unwrap())
    }
    async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
        Ok(serde_json::from_value(serde_json::json!({
            "BTC": {"BTC": submarine_card()}, "L-BTC": {"BTC": submarine_card()}
        }))
        .unwrap())
    }
    async fn create_reverse(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error> {
        self.created
            .lock()
            .unwrap()
            .push(serde_json::to_value(&req).unwrap());
        let id = self.reverse_id.lock().unwrap().clone();
        Ok(serde_json::from_value(serde_json::json!({
            "id": if id.is_empty() { "rev-1".to_string() } else { id },
            "invoice": INVOICE_SIGNET_50K,
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "lockupAddress": "tlq1lockup",
            "refundPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "timeoutBlockHeight": 200,
            "onchainAmount": req
                .onchain_amount
                .unwrap_or_else(|| req.invoice_amount.unwrap() - 550)
                - *self.reverse_shortfall.lock().unwrap(),
            "swapAuth": "secret-auth",
        }))
        .unwrap())
    }
    async fn create_submarine(
        &self,
        req: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error> {
        self.created
            .lock()
            .unwrap()
            .push(serde_json::to_value(req).unwrap());
        let bip21 = self
            .submarine_bip21
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "bitcoin:tb1qlockup?amount=0.000502".into());
        Ok(serde_json::from_value(serde_json::json!({
            "acceptZeroConf": *self.submarine_zero_conf.lock().unwrap(),
            "address": "tb1qlockup",
            "bip21": bip21,
            "claimPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "expectedAmount": self.submarine_expected.lock().unwrap().unwrap_or(50_200),
            "id": "sub-1",
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "timeoutBlockHeight": 200,
            "swapAuth": "secret-auth",
        }))
        .unwrap())
    }
    async fn swap_status(&self, id: &str) -> Result<String, Error> {
        if self.unknown_ids.lock().unwrap().iter().any(|u| u == id) {
            return Err(Error::Generic(format!("the maker does not know {id}")));
        }
        let mut statuses = self.statuses.lock().unwrap();
        if statuses.is_empty() {
            return Err(Error::Generic("script exhausted".into()));
        }
        let status = if statuses.len() > 1 {
            statuses.remove(0)
        } else {
            statuses[0].clone()
        };
        // `!down` scripts one poll the maker does not answer.
        if status == "!down" {
            return Err(Error::HTTPStatusNotSuccess(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({}),
            ));
        }
        Ok(status)
    }
}

#[derive(Default)]
struct FakeFlows {
    verify: Mutex<Vec<(String, String)>>,
    claim: Mutex<Vec<(String, String)>>,
    refund: Mutex<Vec<(String, String)>>,
    reject_lockup: bool,
    /// The lockup chain's tip. The fake lockups time out at block 200.
    tip: u32,
    chain_down: std::sync::atomic::AtomicBool,
    /// The refund reads as confirmed from this check on (1-based);
    /// `None` never.
    refund_confirms_on: Option<u32>,
    confirm_checks: Mutex<u32>,
    /// A claim the chain has stays out of a block. Claims otherwise
    /// confirm as soon as the chain has them.
    claim_unconfirmed: bool,
    /// Claims fail to build, as a maker that answers the cooperative
    /// request badly and a chain client that cannot list the lockup yet
    /// together make them.
    claim_failures: Mutex<u32>,
    /// Whether an unspent output pays the lockup address.
    lockup_funded: bool,
    /// Refund attempts that fail, as an immature timelock does, before
    /// one goes through.
    refund_failures: Mutex<u32>,
    /// Make those failures permanent: a refund that fails the same way
    /// every time.
    refund_failures_permanent: bool,
    /// Txids broadcast and accepted.
    broadcasts: Mutex<Vec<String>>,
    /// Broadcasts refused before one is accepted.
    broadcast_failures: Mutex<u32>,
    /// What a refused broadcast says; "broadcast refused" when unset.
    broadcast_refusal: Mutex<Option<String>>,
    /// What spends the lockup, as `lockup_spender` reports it.
    spender: Mutex<Option<LockupSpender>>,
    /// Txids the chain has, in the mempool or a block.
    on_chain: Mutex<Vec<String>>,
    /// When set, each broadcast records whether this store already held
    /// the transaction being broadcast.
    observe: Mutex<Option<Arc<MemoryStore>>>,
    saved_before_broadcast: Mutex<Vec<bool>>,
    /// What `fee_estimates` answers; [`FAKE_ESTIMATES`] when unset.
    estimates: Mutex<Option<BTreeMap<u32, f64>>>,
    /// `fee_estimates` fails, as an unreachable Esplora does.
    estimates_down: std::sync::atomic::AtomicBool,
    /// The rate each signed claim or refund was built at, in order.
    rates: Mutex<Vec<f64>>,
    /// The SHA-256 of the preimage each claim was built with, in order.
    claim_preimages: Mutex<Vec<String>>,
}

const FAKE_ESTIMATES: [(u32, f64); 3] = [(1, 0.5), (2, 0.3), (6, 0.25)];

fn pubkey_hex(pubkey: &PublicKey) -> String {
    pubkey.to_string()
}

/// What a claim or refund asks of the signer, done for real against a
/// maker key: a cooperative MuSig2 round and a script-path signature,
/// each checked.
async fn exercise_signer(signer: &dyn SpendSigner) -> Result<(), Error> {
    let maker = KeypairSigner::new(key_for(99));
    let session = MusigSession {
        pubkeys: [maker.public_key(), signer.public_key()],
        tweak: [3; 32],
        sighash: [5; 32],
    };
    let ours = signer.musig_nonce(&session).await?;
    let theirs = maker.musig_nonce(&session).await?;
    let their_partial = maker.musig_partial_sign(&session, &theirs, &ours).await?;
    let aggregate = signing::finish_musig(
        signer,
        &session,
        &ours,
        &theirs,
        &their_partial,
        maker.public_key(),
    )
    .await?;
    secp256k1_musig::schnorr::verify(
        &aggregate,
        &session.sighash,
        &session.key_agg_cache()?.agg_pk(),
    )
    .map_err(|e| Error::Generic(format!("aggregate signature: {e}")))?;
    signing::script_path_signature(signer, [6; 32]).await?;
    Ok(())
}

/// Pending once, then ready: lets two futures polled together
/// interleave at the chain step, as a real broadcast would.
struct YieldOnce(bool);

impl std::future::Future for YieldOnce {
    type Output = ();
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0 {
            return std::task::Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}

#[macros::async_trait]
impl SwapFlows for FakeFlows {
    fn verify_lockup(
        &self,
        record: &SwapRecord,
        pubkey: &PublicKey,
        _preimage: &Preimage,
    ) -> Result<(), Error> {
        self.verify
            .lock()
            .unwrap()
            .push((record.id.clone(), pubkey_hex(pubkey)));
        if self.reject_lockup {
            return Err(Error::Generic("tree mismatch".into()));
        }
        Ok(())
    }
    async fn fee_estimates(&self, _record: &SwapRecord) -> Result<BTreeMap<u32, f64>, Error> {
        if self
            .estimates_down
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(Error::Generic("fee estimates unreachable".into()));
        }
        Ok(self
            .estimates
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| FAKE_ESTIMATES.into_iter().collect()))
    }
    async fn sign_claim(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        preimage: &Preimage,
        attempt: &ClaimAttempt<'_>,
    ) -> Result<SignedTx, Error> {
        YieldOnce(false).await;
        self.rates.lock().unwrap().push(attempt.fee_sat_per_vb);
        // As a cooperative claim: the preimage goes out with the request.
        attempt.before_reveal().await?;
        self.claim_preimages
            .lock()
            .unwrap()
            .push(preimage.sha256.to_string());
        {
            let mut failures = self.claim_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(Error::Protocol("partial signature is invalid".into()));
            }
        }
        exercise_signer(signer).await?;
        self.claim
            .lock()
            .unwrap()
            .push((record.id.clone(), pubkey_hex(&signer.public_key())));
        Ok(SignedTx {
            txid: "claim-txid".into(),
            hex: "claim-hex".into(),
        })
    }
    async fn sign_refund(
        &self,
        record: &SwapRecord,
        signer: &dyn SpendSigner,
        fee_sat_per_vb: f64,
    ) -> Result<SignedTx, Error> {
        YieldOnce(false).await;
        self.rates.lock().unwrap().push(fee_sat_per_vb);
        {
            let mut failures = self.refund_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err(if self.refund_failures_permanent {
                    Error::Address("the refund address cannot be spent to".into())
                } else {
                    Error::Locktime("non-final: the timelock has not matured".into())
                });
            }
        }
        exercise_signer(signer).await?;
        self.refund
            .lock()
            .unwrap()
            .push((record.id.clone(), pubkey_hex(&signer.public_key())));
        Ok(SignedTx {
            txid: "refund-txid".into(),
            hex: "refund-hex".into(),
        })
    }
    async fn broadcast(&self, record: &SwapRecord, tx: &SignedTx) -> Result<(), Error> {
        let observe = self.observe.lock().unwrap().clone();
        if let Some(store) = observe {
            let stored = store.get(&record.id).await.unwrap().unwrap();
            let saved = [stored.state.pending_claim, stored.state.pending_refund]
                .contains(&Some(tx.clone()));
            self.saved_before_broadcast.lock().unwrap().push(saved);
        }
        {
            let mut failures = self.broadcast_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                let refusal = self.broadcast_refusal.lock().unwrap().clone();
                return Err(Error::Generic(
                    refusal.unwrap_or_else(|| "broadcast refused".into()),
                ));
            }
        }
        self.broadcasts.lock().unwrap().push(tx.txid.clone());
        self.on_chain.lock().unwrap().push(tx.txid.clone());
        Ok(())
    }
    async fn tx_seen(&self, _record: &SwapRecord, tx: &SignedTx) -> Result<bool, Error> {
        if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Generic("connection refused".into()));
        }
        Ok(self.on_chain.lock().unwrap().contains(&tx.txid))
    }
    async fn lockup_spender(&self, _record: &SwapRecord) -> Result<Option<LockupSpender>, Error> {
        if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Generic("connection refused".into()));
        }
        Ok(self.spender.lock().unwrap().clone())
    }
    async fn lockup_tip_height(&self, _record: &SwapRecord) -> Result<u32, Error> {
        if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Generic("connection refused".into()));
        }
        Ok(self.tip)
    }
    async fn tx_confirmed(&self, record: &SwapRecord, txid: &str) -> Result<bool, Error> {
        if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Generic("connection refused".into()));
        }
        if record.protocol == Protocol::BoltzReverse {
            return Ok(
                !self.claim_unconfirmed && self.on_chain.lock().unwrap().iter().any(|t| t == txid)
            );
        }
        let mut checks = self.confirm_checks.lock().unwrap();
        *checks += 1;
        Ok(self.refund_confirms_on.is_some_and(|n| *checks >= n))
    }
    async fn lockup_outputs(&self, record: &SwapRecord) -> Result<LockupOutputs, Error> {
        let spender = self.lockup_spender(record).await?;
        let refunded = self
            .on_chain
            .lock()
            .unwrap()
            .iter()
            .any(|t| t == "refund-txid");
        Ok(LockupOutputs {
            left: self.lockup_funded && spender.is_none() && !refunded,
            taken: spender.is_some_and(|s| !s.pays_swap),
        })
    }
    async fn lockup_unspent(&self, _record: &SwapRecord) -> Result<bool, Error> {
        if self.chain_down.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Generic("connection refused".into()));
        }
        Ok(self.lockup_funded)
    }
}

fn key_for(index: u64) -> Keypair {
    let mut bytes = [0u8; 32];
    bytes[31] = (index + 1) as u8;
    Keypair::from_secret_key(&Secp256k1::new(), &SecretKey::from_slice(&bytes).unwrap())
}

/// A signer whose keys never leave it: the trait has no way to ask for
/// one, so it stands for a hardware wallet or a remote signer. It logs
/// each signing request.
#[derive(Default)]
struct FakeSigner {
    nonces: MusigNonces,
    requests: Mutex<Vec<(u64, &'static str)>>,
    /// `sign_schnorr` calls to refuse first, as a locked device would.
    locked_schnorr: Mutex<u32>,
}

impl FakeSigner {
    fn log(&self, index: u64, request: &'static str) -> Keypair {
        self.requests.lock().unwrap().push((index, request));
        key_for(index)
    }
    fn requests(&self) -> Vec<(u64, &'static str)> {
        self.requests.lock().unwrap().clone()
    }
}

fn core_err(e: Error) -> SwapError {
    SwapError::from_core(e, None)
}

#[macros::async_trait]
impl SwapSigner for FakeSigner {
    async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError> {
        Ok(key_for(index).public_key())
    }
    async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError> {
        Ok(Preimage::from_swap_key(&key_for(index)))
    }
    async fn sign_schnorr(
        &self,
        index: u64,
        sighash: [u8; 32],
    ) -> Result<schnorr::Signature, SwapError> {
        let keys = self.log(index, "sign_schnorr");
        {
            let mut locked = self.locked_schnorr.lock().unwrap();
            if *locked > 0 {
                *locked -= 1;
                return Err(SwapError::new(SwapErrorCode::SwapFailed, "device locked"));
            }
        }
        Ok(signing::sign_schnorr(&keys, sighash))
    }
    async fn musig_nonce(
        &self,
        index: u64,
        session: &MusigSession,
    ) -> Result<musig::PublicNonce, SwapError> {
        let keys = self.log(index, "musig_nonce");
        self.nonces.generate(&keys, session).map_err(core_err)
    }
    async fn musig_partial_sign(
        &self,
        index: u64,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, SwapError> {
        let keys = self.log(index, "musig_partial_sign");
        self.nonces
            .sign(&keys, session, our_nonce, their_nonce)
            .map_err(core_err)
    }
}

const SPEND_REQUESTS: [&str; 3] = ["musig_nonce", "musig_partial_sign", "sign_schnorr"];

struct Harness {
    kaleido: KaleidoSwap,
    maker: Arc<FakeMaker>,
    flows: Arc<FakeFlows>,
    store: Arc<MemoryStore>,
    signer: Arc<FakeSigner>,
}

fn harness_with(store: Arc<MemoryStore>, flows: FakeFlows) -> Harness {
    harness_with_headroom(store, flows, None)
}

fn harness_with_headroom(
    store: Arc<MemoryStore>,
    flows: FakeFlows,
    reverse_timeout_headroom: Option<ReverseTimeoutHeadroom>,
) -> Harness {
    harness_with_options(store, flows, |o| {
        o.reverse_timeout_headroom = reverse_timeout_headroom
    })
    .unwrap()
}

fn harness_with_options(
    store: Arc<MemoryStore>,
    flows: FakeFlows,
    tweak: impl FnOnce(&mut KaleidoSwapOptions),
) -> Result<Harness, SwapError> {
    let maker = Arc::new(FakeMaker::default());
    let flows = Arc::new(flows);
    let signer = Arc::new(FakeSigner::default());
    let mut options = KaleidoSwapOptions {
        network: Network::Signet,
        store: store.clone(),
        signer: signer.clone(),
        maker_url: None,
        api_key: None,
        bitcoin_esplora_url: None,
        liquid_esplora_url: None,
        poll_interval: Some(Duration::from_millis(1)),
        fee_sat_per_vb: None,
        fee_policy: None,
        quote_ttl: None,
        maker_timeout: None,
        reverse_timeout_headroom: None,
    };
    tweak(&mut options);
    let kaleido = KaleidoSwap::with_seams(
        options,
        "https://maker.example/v2".into(),
        maker.clone(),
        flows.clone(),
    )?;
    Ok(Harness {
        kaleido,
        maker,
        flows,
        store,
        signer,
    })
}

fn harness() -> Harness {
    harness_with(Arc::new(MemoryStore::new()), FakeFlows::default())
}

fn reverse_request(amount: u64) -> QuoteRequest {
    QuoteRequest {
        pay: Asset::BtcLightning,
        receive: Asset::BtcLiquid,
        amount: Amount::Pay(amount),
    }
}

fn submarine_request(invoice: &str) -> QuoteRequest {
    QuoteRequest {
        pay: Asset::BtcOnchain,
        receive: Asset::BtcLightning,
        amount: Amount::Invoice(invoice.into()),
    }
}

async fn reverse_quote(h: &Harness) -> Quote {
    h.kaleido
        .quote(reverse_request(50_000))
        .await
        .unwrap()
        .quote()
        .unwrap()
}

#[macros::async_test_all]
async fn reverse_quote_prices_from_the_card_and_binds_its_hash() {
    let q = reverse_quote(&harness()).await;
    assert_eq!(q.protocol, Protocol::BoltzReverse);
    assert_eq!(q.from_amount, 50_000);
    assert_eq!(
        q.fees,
        Fees {
            maker: 250,
            miner: 300,
            partner: 0,
        }
    );
    assert_eq!(q.to_amount, 49_450);
    assert_eq!(q.binding.pair_hash, "rev-hash");
}

/// A keyed card's `percentage` already includes the partner fee, so the
/// amounts come from it unchanged; `partnerPercentage` only splits the
/// line out, and the lines still add up to what the swap costs.
#[macros::async_test_all]
async fn a_keyed_card_shows_the_partner_fee_as_its_own_line() {
    let h = harness();
    // 0.5 % maker fee plus a 0.1 % partner fee.
    *h.maker.reverse_percentage.lock().unwrap() = Some(0.6);
    *h.maker.reverse_partner_percentage.lock().unwrap() = Some(0.1);
    let q = reverse_quote(&h).await;
    assert_eq!(
        q.fees,
        Fees {
            maker: 250,
            miner: 300,
            partner: 50,
        }
    );
    assert_eq!(q.to_amount, 49_400);
    assert_eq!(
        q.from_amount - q.to_amount,
        q.fees.maker + q.fees.partner + q.fees.miner
    );
}

/// The two lines are rounded the way the maker charges them: the
/// partner's part floored, the maker's own part rounded up exactly as it is
/// without a key. Rounding their sum up instead would overstate a keyed
/// quote by a satoshi more than an anonymous one.
#[test]
fn the_service_fee_splits_into_lines_rounded_like_the_maker_charges() {
    // 0.5 % + 0.1 % of 12 345: ceil(61.725) = 62 and floor(12.345) = 12.
    assert_eq!(split_service_fee(12_345, 0.6, Some(0.1)), (62, 12));
    // Without a partner fee the maker's line is the anonymous one.
    assert_eq!(split_service_fee(12_345, 0.5, None), (62, 0));
    assert_eq!(
        split_service_fee(12_345, 0.5, None).0,
        percent_fee(12_345, 0.5)
    );
    // A partner percentage above the card's own is not trusted.
    assert_eq!(split_service_fee(12_345, 0.5, Some(0.6)), (62, 0));
    for bogus in [Some(0.0), Some(-0.1), Some(f64::NAN)] {
        assert_eq!(split_service_fee(50_000, 0.6, bogus), (300, 0), "{bogus:?}");
    }
    // Out-of-range percentages never yield more than the amount, so the
    // quote's additions cannot overflow even without the callers' guard.
    for (percent, partner) in [(150.0, 150.0), (100.0, 100.0), (250.0, 120.0)] {
        let (own, part) = split_service_fee(10_000, percent, Some(partner));
        assert!(part <= 10_000, "{percent}/{partner}: {part}");
        assert!(own.checked_add(part).is_some(), "{percent}/{partner}");
    }
}

#[macros::async_test_all]
async fn a_receive_amount_inverts_the_fee_formula() {
    let h = harness();
    let q = h
        .kaleido
        .quote(QuoteRequest {
            amount: Amount::Receive(49_450),
            ..reverse_request(0)
        })
        .await
        .unwrap()
        .quote()
        .unwrap();
    assert!(q.to_amount >= 49_450, "{}", q.to_amount);
    assert!(q.from_amount - 50_000 <= 1, "{}", q.from_amount);
}

#[macros::async_test_all]
async fn refusals_are_values() {
    let h = harness();
    let below = h
        .kaleido
        .quote(reverse_request(1))
        .await
        .unwrap()
        .quote()
        .unwrap_err();
    assert_eq!(below.reason, QuoteRefusalReason::AmountBelowMin);
    assert_eq!(
        below.limits,
        Some(Limits {
            min: 10_000,
            max: 1_000_000
        })
    );

    // Every route the engine reaches but this layer does not is refused
    // with a pointer to where it lives.
    let rgb = "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd".to_string();
    for (pay, receive, says) in [
        (Asset::BtcArkade, Asset::BtcLightning, "Arkade"),
        (Asset::BtcLightning, Asset::UsdtLiquid, "Liquid spend"),
        (Asset::BtcOnchain, Asset::BtcLiquid, "chain swap"),
        (
            Asset::BtcLightning,
            Asset::RgbOnchain {
                contract_id: rgb.clone(),
            },
            "RGB swap",
        ),
        (
            Asset::BtcOnchain,
            Asset::RgbOnchain {
                contract_id: rgb.clone(),
            },
            "RGB swap",
        ),
        (
            Asset::BtcLightning,
            Asset::RgbLightning { contract_id: rgb },
            "RGB over Lightning",
        ),
        (Asset::BtcSpark, Asset::BtcLiquid, "Spark"),
        (Asset::BtcLightning, Asset::BtcLightning, "not a route"),
    ] {
        let refusal = h
            .kaleido
            .quote(QuoteRequest {
                pay: pay.clone(),
                receive: receive.clone(),
                amount: Amount::Pay(50_000),
            })
            .await
            .unwrap()
            .quote()
            .unwrap_err();
        assert_eq!(refusal.reason, QuoteRefusalReason::PairUnavailable);
        assert_eq!((refusal.from_asset, refusal.to_asset), (pay, receive));
        assert!(refusal.message.contains(says), "{}", refusal.message);
    }
}

#[macros::async_test_all]
async fn the_amount_must_be_the_kind_the_route_is_priced_by() {
    let h = harness();
    let invoice_from_lightning = h
        .kaleido
        .quote(QuoteRequest {
            amount: Amount::Invoice(INVOICE_SIGNET_50K.into()),
            ..reverse_request(0)
        })
        .await
        .unwrap_err();
    assert_eq!(invoice_from_lightning.code, SwapErrorCode::InvalidAmount);

    let amount_to_lightning = h
        .kaleido
        .quote(QuoteRequest {
            amount: Amount::Receive(50_000),
            ..submarine_request("")
        })
        .await
        .unwrap_err();
    assert_eq!(amount_to_lightning.code, SwapErrorCode::InvalidDestination);
}

#[macros::async_test_all]
async fn an_expired_invoice_is_refused_locally_and_bounds_the_quote() {
    let h = harness();
    let err = h
        .kaleido
        .quote(submarine_request(&invoice_expiring_in(-60)))
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::InvoiceExpired, "{}", err.message);

    // So is one with less than the minimum validity left.
    let margin = MIN_INVOICE_VALIDITY.as_secs() as i64;
    let err = h
        .kaleido
        .quote(submarine_request(&invoice_expiring_in(margin - 60)))
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::InvoiceExpired, "{}", err.message);

    // A quote lasts no longer than its invoice stays usable.
    let q = h
        .kaleido
        .quote(submarine_request(&invoice_expiring_in(margin + 120)))
        .await
        .unwrap()
        .quote()
        .unwrap();
    assert!(q.expires_at <= unix_now() + 120, "{}", q.expires_at);

    // `start` reads the invoice itself, not only the quote's expiry.
    let stale = Quote {
        binding: QuoteBinding {
            invoice: Some(invoice_expiring_in(-60)),
            ..q.binding.clone()
        },
        ..q
    };
    let err = h
        .kaleido
        .start(
            &stale,
            StartOptions {
                refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::InvoiceExpired, "{}", err.message);
    assert!(
        h.maker.created.lock().unwrap().is_empty(),
        "nothing reached the maker"
    );
    assert_eq!(
        serde_json::to_value(SwapErrorCode::InvoiceExpired).unwrap(),
        "INVOICE_EXPIRED"
    );
}

#[test]
fn a_liquid_deposit_is_the_smallest_one_that_covers_the_invoice() {
    // Amounts a KaleidoSwap maker asked for at 0.35 % and 500 sat.
    for (invoice, deposit) in [
        (50_000, 50_677),
        (60_000, 60_712),
        (60_001, 60_713),
        (75_123, 75_888),
        (100_000, 100_852),
    ] {
        assert_eq!(deposit_covering(invoice, 500, 0.35), deposit);
    }
    let net = |deposit: u64, rate: u64| deposit - deposit * rate / 1_000_000;
    for (percent, rate) in [
        (0.0, 0),
        (0.1, 1_000),
        (0.35, 3_500),
        (0.9, 9_000),
        (50.0, 500_000),
    ] {
        for target in 1_000..3_000 {
            let deposit = deposit_covering(target, 150, percent);
            assert!(net(deposit, rate) >= target + 150, "{percent} {target}");
            assert!(net(deposit - 1, rate) < target + 150, "{percent} {target}");
        }
    }
    assert_eq!(deposit_covering(u64::MAX, 500, 99.0), u64::MAX);
}

#[macros::async_test_all]
async fn a_liquid_submarine_is_priced_on_the_deposit() {
    let h = harness();
    let mut request = submarine_request(&fresh_invoice());
    request.pay = Asset::BtcLiquid;
    let q = h.kaleido.quote(request).await.unwrap().quote().unwrap();
    assert_eq!(q.to_amount, 50_000);
    // 0.1 % of 50 200, where the invoice alone gives 50.
    assert_eq!(q.from_amount, 50_200);
    assert_eq!(
        q.from_amount - q.to_amount,
        q.fees.maker + q.fees.partner + q.fees.miner
    );
}

#[macros::async_test_all]
async fn submarine_is_priced_against_the_invoice_and_checks_its_network() {
    let h = harness();
    let invoice = fresh_invoice();
    let q = h
        .kaleido
        .quote(submarine_request(&invoice))
        .await
        .unwrap()
        .quote()
        .unwrap();
    assert_eq!(q.protocol, Protocol::BoltzSubmarine);
    assert_eq!(q.to_amount, 50_000);
    assert_eq!(q.from_amount, 50_000 + 50 + 150);
    assert_eq!(q.binding.invoice.as_deref(), Some(invoice.as_str()));

    let wrong = h
        .kaleido
        .quote(submarine_request(INVOICE_REGTEST_100K))
        .await
        .unwrap_err();
    assert_eq!(wrong.code, SwapErrorCode::WrongNetworkAddress);
}

#[macros::async_test_all]
async fn start_validates_verifies_and_persists_before_returning() {
    let h = harness();
    let q = reverse_quote(&h).await;

    let wrong = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("ex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j20sf6s5".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(wrong.code, SwapErrorCode::WrongNetworkAddress);
    // A right-looking prefix is not an address.
    let malformed = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1qnotanaddress".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(malformed.code, SwapErrorCode::InvalidDestination);
    let none = h
        .kaleido
        .start(&q, StartOptions::default())
        .await
        .unwrap_err();
    assert_eq!(none.code, SwapErrorCode::InvalidDestination);
    assert!(
        h.maker.created.lock().unwrap().is_empty(),
        "nothing reached the maker"
    );

    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(swap.id(), "rev-1");
    assert_eq!(swap.phase(), SwapPhase::AwaitingFunding);
    assert_eq!(swap.action().invoice.as_deref(), Some(INVOICE_SIGNET_50K));
    assert_eq!(
        *h.flows.verify.lock().unwrap(),
        vec![("rev-1".to_string(), pubkey_hex(&key_for(0).public_key()))]
    );

    let req = h.maker.created.lock().unwrap()[0].clone();
    assert_eq!(req["from"], "BTC");
    assert_eq!(req["to"], "L-BTC");
    assert_eq!(req["invoiceAmount"], 50_000);
    assert_eq!(req["pairHash"], "rev-hash");
    assert_eq!(req["claimPublicKey"], pubkey_hex(&key_for(0).public_key()));

    let record = h.store.get("rev-1").await.unwrap().unwrap();
    assert_eq!(record.phase, SwapPhase::AwaitingFunding);
    assert_eq!(record.state.swap_index, 0);
    let json = serde_json::to_value(&record).unwrap();
    assert_eq!(json["state"]["response"]["swapAuth"], "secret-auth");
    assert_eq!(json["state"]["response"]["onchainAmount"], 49_450);
    assert_eq!(json["network"], "signet");
    // The record round-trips through JSON unchanged.
    let back: SwapRecord = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&back).unwrap(), json);
}

#[macros::async_test_all]
async fn a_lockup_that_does_not_match_our_key_never_reaches_the_store() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            reject_lockup: true,
            ..Default::default()
        },
    );
    let q = reverse_quote(&h).await;
    let err = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::LockupMismatch);
    assert!(h.store.get("rev-1").await.unwrap().is_none());
}

#[macros::async_test_all]
async fn a_reverse_lockup_too_close_to_its_timeout_is_never_handed_out() {
    // L-BTC needs 120 blocks of headroom; the fake lockup times out at 200.
    for (flows, code) in [
        (
            FakeFlows {
                tip: 81,
                ..Default::default()
            },
            SwapErrorCode::SwapExpired,
        ),
        (
            FakeFlows {
                chain_down: true.into(),
                ..Default::default()
            },
            SwapErrorCode::ChainUnreachable,
        ),
    ] {
        let store = Arc::new(MemoryStore::new());
        let h = harness_with(store.clone(), flows);
        let q = reverse_quote(&h).await;
        let err = h
            .kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, code, "{}", err.message);
        assert!(err.swap_id.is_some());
        assert!(store.list().await.unwrap().is_empty(), "nothing persisted");
    }

    // Exactly enough headroom is not enough; one block more is.
    let at_edge = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            tip: 80,
            ..Default::default()
        },
    );
    let q = reverse_quote(&at_edge).await;
    let err = at_edge
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapExpired);
    let roomy = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            tip: 79,
            ..Default::default()
        },
    );
    let q = reverse_quote(&roomy).await;
    roomy
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

#[macros::async_test_all]
async fn the_reverse_timeout_headroom_can_be_overridden_down_to_its_floor() {
    // The fake L-BTC lockup times out at block 200; the default needs 120
    // blocks left, so a tip of 100 is refused by default.
    let start_at = |tip: u32, headroom: Option<ReverseTimeoutHeadroom>| async move {
        let h = harness_with_headroom(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                tip,
                ..Default::default()
            },
            headroom,
        );
        let q = reverse_quote(&h).await;
        h.kaleido
            .start(
                &q,
                StartOptions {
                    destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                    ..Default::default()
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| e.code)
    };
    assert_eq!(start_at(100, None).await, Err(SwapErrorCode::SwapExpired));
    let liquid = |blocks| {
        Some(ReverseTimeoutHeadroom {
            liquid_blocks: Some(blocks),
            ..Default::default()
        })
    };
    assert_eq!(start_at(100, liquid(90)).await, Ok(()));
    assert_eq!(
        start_at(110, liquid(90)).await,
        Err(SwapErrorCode::SwapExpired)
    );
    // An override for the other chain leaves this one at its default.
    let bitcoin = Some(ReverseTimeoutHeadroom {
        bitcoin_blocks: Some(1),
        ..Default::default()
    });
    assert_eq!(
        start_at(100, bitcoin).await,
        Err(SwapErrorCode::SwapExpired)
    );
    // Below one and a half times the claim margin (90 on Liquid) is
    // raised to it.
    assert_eq!(start_at(109, liquid(1)).await, Ok(()));
    assert_eq!(
        start_at(110, liquid(1)).await,
        Err(SwapErrorCode::SwapExpired)
    );

    use crate::swaps::ClaimPolicy;
    let bitcoin_chain = ChainKind::Bitcoin(BitcoinChain::BitcoinSignet);
    assert_eq!(
        reverse_timeout_headroom(bitcoin_chain, ReverseTimeoutHeadroom::default()),
        2 * ClaimPolicy::BITCOIN_SAFETY_MARGIN_BLOCKS
    );
    let wire: ReverseTimeoutHeadroom =
        serde_json::from_value(serde_json::json!({"liquidBlocks": 90})).unwrap();
    assert_eq!(wire.liquid_blocks, Some(90));
    assert!(
        serde_json::from_value::<ReverseTimeoutHeadroom>(serde_json::json!({"liquid": 90}))
            .is_err()
    );
}

#[macros::async_test_all]
async fn each_swap_takes_a_fresh_index_and_expired_quotes_are_refused() {
    let h = harness();
    let q = reverse_quote(&h).await;
    let dest = || StartOptions {
        destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
        ..Default::default()
    };
    h.kaleido.start(&q, dest()).await.unwrap();
    *h.maker.reverse_id.lock().unwrap() = "rev-2".into();
    h.kaleido.start(&q, dest()).await.unwrap();
    let keys: Vec<String> = h
        .maker
        .created
        .lock()
        .unwrap()
        .iter()
        .map(|c| c["claimPublicKey"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        keys,
        vec![
            pubkey_hex(&key_for(0).public_key()),
            pubkey_hex(&key_for(1).public_key())
        ]
    );

    let expired = Quote { expires_at: 0, ..q };
    let err = h.kaleido.start(&expired, dest()).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::QuoteExpired);
}

#[macros::async_test_all]
async fn start_keeps_the_first_record_for_an_existing_id() {
    let h = harness();
    let first = started_reverse(&h).await.record();
    let q = reverse_quote(&h).await;
    let err = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::MakerRejected);
    let stored = h.store.get("rev-1").await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(stored).unwrap(),
        serde_json::to_value(first).unwrap()
    );
}

#[macros::async_test_all]
async fn concurrent_starts_create_one_record() {
    let h = harness();
    let q = reverse_quote(&h).await;
    let destination = || StartOptions {
        destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
        ..Default::default()
    };
    let (first, second) = futures_util::future::join(
        h.kaleido.start(&q, destination()),
        h.kaleido.start(&q, destination()),
    )
    .await;
    assert_eq!(first.is_ok() as u8 + second.is_ok() as u8, 1);
    let refused = first.err().or_else(|| second.err()).unwrap();
    assert_eq!(refused.code, SwapErrorCode::MakerRejected);
    let records = h.store.list().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].phase, SwapPhase::AwaitingFunding);
}

#[macros::async_test_all]
async fn stored_records_stay_with_their_origin_and_network() {
    let h = harness();
    let swap = started_reverse(&h).await;
    let mut record = swap.record();

    record.maker_url = "https://MAKER.example:443/v2/".into();
    h.store.put(&record).await.unwrap();
    h.kaleido.swap("rev-1").await.unwrap();
    swap.reload().await.unwrap();

    record.maker_url = "https://maker.example/another/base".into();
    h.store.put(&record).await.unwrap();
    assert_eq!(
        swap.reload().await.unwrap_err().code,
        SwapErrorCode::StoreFailed
    );

    record.maker_url = "https://other.example/v2".into();
    h.store.put(&record).await.unwrap();
    assert_eq!(
        swap.reload().await.unwrap_err().code,
        SwapErrorCode::StoreFailed
    );
    assert_eq!(
        h.kaleido.swap("rev-1").await.unwrap_err().code,
        SwapErrorCode::StoreFailed
    );

    record.maker_url = "https://maker.example/v2".into();
    record.network = Network::Regtest;
    h.store.put(&record).await.unwrap();
    let report = h.kaleido.resume().await.unwrap();
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].error.code, SwapErrorCode::StoreFailed);
    assert!(report.resumed.is_empty());
}

/// The preimage hash each reverse create sent, in order.
fn created_preimage_hashes(maker: &FakeMaker) -> Vec<String> {
    maker
        .created
        .lock()
        .unwrap()
        .iter()
        .map(|c| c["preimageHash"].as_str().unwrap().to_string())
        .collect()
}

#[macros::async_test_all]
async fn reverse_swaps_on_one_index_get_distinct_preimages() {
    // Two stores that both start at index 0 under one signer.
    let dest = || StartOptions {
        destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
        ..Default::default()
    };
    let (a, b) = (harness(), harness());
    let swap_a = a
        .kaleido
        .start(&reverse_quote(&a).await, dest())
        .await
        .unwrap();
    let swap_b = b
        .kaleido
        .start(&reverse_quote(&b).await, dest())
        .await
        .unwrap();
    assert_eq!(swap_a.record().state.swap_index, 0);
    assert_eq!(swap_b.record().state.swap_index, 0);

    let hash_a = created_preimage_hashes(&a.maker).remove(0);
    let hash_b = created_preimage_hashes(&b.maker).remove(0);
    let unsalted = Preimage::from_swap_key(&key_for(0)).sha256.to_string();
    assert_ne!(hash_a, hash_b);
    assert_ne!(hash_a, unsalted);
    assert_ne!(hash_b, unsalted);

    // The salt is kept on the record, and the claim is built with the
    // preimage whose hash the maker was given.
    let salt = swap_a.record().state.preimage_salt.clone().unwrap();
    assert_eq!(salt.len(), 64);
    assert_eq!(
        a.store.list().await.unwrap()[0].state.preimage_salt,
        Some(salt)
    );
    a.maker.script(&["transaction.confirmed"]);
    swap_a.tick().await.unwrap();
    assert_eq!(*a.flows.claim_preimages.lock().unwrap(), vec![hash_a]);
}

#[macros::async_test_all]
async fn a_reverse_record_without_a_salt_claims_with_the_signers_preimage() {
    // A record written before the salt was kept.
    let h = harness();
    let q = reverse_quote(&h).await;
    let started = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut record = started.record();
    record.state.preimage_salt = None;
    let json = serde_json::to_value(&record).unwrap();
    assert!(json["state"].get("preimageSalt").is_none());
    h.store
        .put(&serde_json::from_value(json).unwrap())
        .await
        .unwrap();

    let swap = h.kaleido.swap(&record.id).await.unwrap();
    h.maker.script(&["transaction.confirmed"]);
    swap.tick().await.unwrap();
    assert_eq!(
        *h.flows.claim_preimages.lock().unwrap(),
        vec![Preimage::from_swap_key(&key_for(0)).sha256.to_string()]
    );
}

#[macros::async_test_all]
async fn an_unreadable_preimage_salt_stops_the_claim() {
    let h = harness();
    let q = reverse_quote(&h).await;
    let started = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut record = started.record();
    record.state.preimage_salt = Some("not hex".into());
    h.store.put(&record).await.unwrap();

    let swap = h.kaleido.swap(&record.id).await.unwrap();
    h.maker.script(&["transaction.confirmed"]);
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::StoreFailed, "{err}");
    assert!(h.flows.claim_preimages.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn a_submarine_record_has_no_preimage_salt() {
    let h = harness();
    let swap = started_submarine(&h).await;
    assert_eq!(swap.record().state.preimage_salt, None);
}

#[macros::async_test_all]
async fn start_checks_the_create_response_against_the_quote() {
    let dest = || StartOptions {
        destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
        ..Default::default()
    };

    // A payout below what the accepted terms promise.
    let h = harness();
    let q = reverse_quote(&h).await;
    *h.maker.reverse_shortfall.lock().unwrap() = 1;
    let err = h.kaleido.start(&q, dest()).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
    assert!(h.store.list().await.unwrap().is_empty());

    // An invoice for a different amount than was requested: the stub
    // always answers with a 50 000 sat invoice.
    let h = harness();
    let q = h
        .kaleido
        .quote(reverse_request(40_000))
        .await
        .unwrap()
        .quote()
        .unwrap();
    let err = h.kaleido.start(&q, dest()).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
    assert!(h.store.list().await.unwrap().is_empty());

    // A pair whose terms moved since the quote is not created against.
    let h = harness();
    let q = reverse_quote(&h).await;
    *h.maker.reverse_card_hash.lock().unwrap() = Some("other-hash".into());
    let err = h.kaleido.start(&q, dest()).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::QuoteExpired);
    assert!(
        h.maker.created.lock().unwrap().is_empty(),
        "nothing was created"
    );

    // A submarine lockup larger than the quoted amount.
    let h = harness();
    let q = h
        .kaleido
        .quote(submarine_request(&fresh_invoice()))
        .await
        .unwrap()
        .quote()
        .unwrap();
    *h.maker.submarine_expected.lock().unwrap() = Some(q.from_amount + 1);
    let refund = StartOptions {
        refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
        ..Default::default()
    };
    let err = h.kaleido.start(&q, refund).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
    assert!(h.store.list().await.unwrap().is_empty());
}

#[macros::async_test_all]
async fn a_failed_reverse_swap_is_failed_not_refundable() {
    let h = harness();
    let q = reverse_quote(&h).await;
    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    h.maker
        .script(&["transaction.mempool", "invoice.failedToPay"]);
    let mut seen = vec![];
    let err = swap.watch(|p| seen.push(p)).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
    assert_eq!(seen, vec![SwapPhase::Funded, SwapPhase::Failed]);
    assert!(h.flows.refund.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn one_swap_the_maker_cannot_report_does_not_stop_the_others() {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    let q = reverse_quote(&first).await;
    let dest = || StartOptions {
        destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
        ..Default::default()
    };
    *first.maker.reverse_id.lock().unwrap() = "a-pruned".into();
    first.kaleido.start(&q, dest()).await.unwrap();
    *first.maker.reverse_id.lock().unwrap() = "b-claimable".into();
    first.kaleido.start(&q, dest()).await.unwrap();

    let second = harness_with(store.clone(), FakeFlows::default());
    second
        .maker
        .unknown_ids
        .lock()
        .unwrap()
        .push("a-pruned".into());
    second.maker.script(&["transaction.confirmed"]);
    let report = second.kaleido.resume().await.unwrap();
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].id, "a-pruned");
    assert_eq!(report.resumed.len(), 1);
    assert_eq!(report.resumed[0].id(), "b-claimable");
    assert_eq!(
        second.flows.claim.lock().unwrap().len(),
        1,
        "the claimable swap was claimed"
    );
    assert!(
        store.get("a-pruned").await.unwrap().is_some(),
        "the unreadable one stays in the store"
    );
}

#[macros::async_test_all]
async fn a_fixed_receive_amount_is_asked_of_the_maker_exactly() {
    let h = harness();
    let q = h
        .kaleido
        .quote(QuoteRequest {
            amount: Amount::Receive(49_450),
            ..reverse_request(0)
        })
        .await
        .unwrap()
        .quote()
        .unwrap();
    assert!(q.binding.exact_receive);
    assert_eq!(q.to_amount, 49_450);
    assert_eq!(q.from_amount, 50_000);
    h.kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let created = h.maker.created.lock().unwrap().last().cloned().unwrap();
    assert_eq!(created["onchainAmount"], 49_450);
    assert!(created.get("invoiceAmount").is_none(), "{created}");

    // A pay-side quote still fixes the invoice.
    let q = reverse_quote(&h).await;
    assert!(!q.binding.exact_receive);
}

#[macros::async_test_all]
async fn a_fixed_receive_amount_refuses_an_invoice_above_the_quote() {
    let h = harness();
    // 49_449 is quoted at 49_999; the maker invoices 50_000 for it.
    let q = h
        .kaleido
        .quote(QuoteRequest {
            amount: Amount::Receive(49_449),
            ..reverse_request(0)
        })
        .await
        .unwrap()
        .quote()
        .unwrap();
    assert_eq!(q.from_amount, 49_999);
    let err = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::LockupMismatch, "{err}");
    assert!(h.store.list().await.unwrap().is_empty());
}

#[macros::async_test_all]
async fn a_pair_card_with_an_unusable_percentage_is_refused_not_priced() {
    let h = harness();
    for percentage in [100.0, 250.0, -1.0] {
        *h.maker.reverse_percentage.lock().unwrap() = Some(percentage);
        let refusal = h
            .kaleido
            .quote(QuoteRequest {
                amount: Amount::Receive(50_000),
                ..reverse_request(0)
            })
            .await
            .unwrap()
            .quote()
            .unwrap_err();
        assert_eq!(
            refusal.reason,
            QuoteRefusalReason::PairUnavailable,
            "{percentage}"
        );
    }
}

#[macros::async_test_all]
async fn a_maker_supplied_id_that_is_not_a_plain_token_is_refused() {
    let h = harness();
    let q = reverse_quote(&h).await;
    *h.maker.reverse_id.lock().unwrap() = "../x".into();
    let err = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::MakerRejected);
    assert!(h.store.list().await.unwrap().is_empty());
}

#[macros::async_test_all]
async fn reverse_runs_to_settled_and_claims_once_on_confirmation() {
    let h = harness();
    let q = reverse_quote(&h).await;
    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    h.maker.script(&[
        "swap.created",
        "transaction.mempool",
        "transaction.confirmed",
        "transaction.confirmed", // still reported after our claim broadcast
        "invoice.settled",
    ]);
    let mut seen = vec![];
    let done = swap.watch(|p| seen.push(p)).await.unwrap();
    assert_eq!(
        seen,
        vec![
            SwapPhase::Funded,
            SwapPhase::Locked,
            SwapPhase::Claiming,
            SwapPhase::Settled
        ]
    );
    assert_eq!(h.flows.claim.lock().unwrap().len(), 1);
    assert_eq!(done.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(
        h.store.get("rev-1").await.unwrap().unwrap().phase,
        SwapPhase::Settled
    );
}

#[macros::async_test_all]
async fn a_signer_that_keeps_its_key_claims_a_reverse_swap() {
    let h = harness();
    let swap = started_reverse(&h).await;
    assert!(h.signer.requests().is_empty());
    h.maker.script(&[
        "transaction.mempool",
        "transaction.confirmed",
        "transaction.confirmed",
        "invoice.settled",
    ]);
    let done = swap.settled().await.unwrap();
    assert_eq!(done.phase, SwapPhase::Settled);
    let index = done.state.swap_index;
    assert_eq!(
        h.signer.requests(),
        SPEND_REQUESTS.map(|r| (index, r)).to_vec()
    );
    assert_eq!(
        *h.flows.claim.lock().unwrap(),
        vec![(
            "rev-1".to_string(),
            pubkey_hex(&key_for(index).public_key())
        )]
    );
}

#[macros::async_test_all]
async fn a_signer_that_keeps_its_key_refunds_a_submarine_swap() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            refund_confirms_on: Some(2),
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    assert!(h.signer.requests().is_empty());
    h.maker
        .script(&["transaction.mempool", "invoice.failedToPay"]);
    let err = swap.settled().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
    assert_eq!(swap.phase(), SwapPhase::Refunded);
    let index = swap.record().state.swap_index;
    assert_eq!(
        h.signer.requests(),
        SPEND_REQUESTS.map(|r| (index, r)).to_vec()
    );
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
}

#[macros::async_test_all]
async fn a_signer_that_refuses_fails_the_spend_with_its_reason() {
    struct Refusing;
    fn locked() -> SwapError {
        SwapError::new(SwapErrorCode::Aborted, "device locked")
    }
    #[macros::async_trait]
    impl SwapSigner for Refusing {
        async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError> {
            Ok(key_for(index).public_key())
        }
        async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError> {
            Ok(Preimage::from_swap_key(&key_for(index)))
        }
        async fn sign_schnorr(
            &self,
            _index: u64,
            _sighash: [u8; 32],
        ) -> Result<schnorr::Signature, SwapError> {
            Err(locked())
        }
        async fn musig_nonce(
            &self,
            _index: u64,
            _session: &MusigSession,
        ) -> Result<musig::PublicNonce, SwapError> {
            Err(locked())
        }
        async fn musig_partial_sign(
            &self,
            _index: u64,
            _session: &MusigSession,
            _our_nonce: &musig::PublicNonce,
            _their_nonce: &musig::PublicNonce,
        ) -> Result<musig::PartialSignature, SwapError> {
            Err(locked())
        }
    }
    let h = harness();
    let record = started_reverse(&h).await.record();
    let indexed = IndexedSigner::new(&Refusing, record.state.swap_index)
        .await
        .unwrap();
    let err = h
        .flows
        .sign_claim(
            &record,
            &indexed,
            &Preimage::from_swap_key(&key_for(0)),
            &ClaimAttempt {
                fee_sat_per_vb: 1.0,
                preimage_out: false.into(),
                swap: None,
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("device locked"), "{err}");
    assert!(h.flows.claim.lock().unwrap().is_empty());
    let coded = SwapError::from_core(err, Some(&record.id));
    assert_eq!(coded.code, SwapErrorCode::Aborted);
    assert_eq!(coded.swap_id.as_deref(), Some(record.id.as_str()));
}

#[macros::async_test_all]
async fn a_refund_the_signer_refuses_once_is_retried_not_failed() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            refund_confirms_on: Some(2),
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    *h.signer.locked_schnorr.lock().unwrap() = 1;
    h.maker
        .script(&["transaction.mempool", "invoice.failedToPay"]);
    let err = swap.settled().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
    assert_eq!(swap.phase(), SwapPhase::Refunded);
    let schnorr = h
        .signer
        .requests()
        .iter()
        .filter(|(_, r)| *r == "sign_schnorr")
        .count();
    assert_eq!(schnorr, 2);
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
}

#[macros::async_test_all]
async fn settled_rejects_with_the_terminal_reason() {
    let h = harness();
    let q = reverse_quote(&h).await;
    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    h.maker.script(&["swap.created", "swap.expired"]);
    let err = swap.settled().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapExpired);
    assert_eq!(err.swap_id.as_deref(), Some("rev-1"));
    assert!(
        h.flows.refund.lock().unwrap().is_empty(),
        "a reverse swap has nothing of ours to refund"
    );
}

#[macros::async_test_all]
async fn submarine_funding_then_a_failed_payment_refunds_on_its_own() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            refund_confirms_on: Some(2),
            ..Default::default()
        },
    );
    let q = h
        .kaleido
        .quote(submarine_request(&fresh_invoice()))
        .await
        .unwrap()
        .quote()
        .unwrap();

    let none = h
        .kaleido
        .start(&q, StartOptions::default())
        .await
        .unwrap_err();
    assert_eq!(none.code, SwapErrorCode::RefundAddressRequired);
    let wrong = h
        .kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(wrong.code, SwapErrorCode::WrongNetworkAddress);
    let malformed = h
        .kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("tb1qnotanaddress".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(malformed.code, SwapErrorCode::InvalidDestination);

    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        swap.action(),
        SwapAction {
            funding_address: Some("tb1qlockup".into()),
            funding_amount: Some(50_200),
            bip21: Some("bitcoin:tb1qlockup?amount=0.000502".into()),
            zero_conf_limit: Some(0),
            invoice: None,
        }
    );
    assert_eq!(
        h.maker.created.lock().unwrap()[0]["invoice"],
        q.binding.invoice.clone().unwrap()
    );

    // A submarine maker never reports a refund: it stays at the status
    // that made the swap refundable. The refund ends the swap once the
    // chain client sees it confirmed.
    h.maker
        .script(&["transaction.mempool", "invoice.failedToPay"]);
    let mut seen = vec![];
    let err = swap.watch(|p| seen.push(p)).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
    assert_eq!(
        seen,
        vec![
            SwapPhase::Funded,
            SwapPhase::Refundable,
            SwapPhase::Refunding,
            SwapPhase::Refunded
        ]
    );
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
    assert_eq!(swap.record().raw_status, "invoice.failedToPay");
    assert_eq!(
        h.kaleido.swap(&swap.id()).await.unwrap().phase(),
        SwapPhase::Refunded
    );
}

async fn started_submarine(h: &Harness) -> Swap {
    let q = h
        .kaleido
        .quote(submarine_request(&fresh_invoice()))
        .await
        .unwrap()
        .quote()
        .unwrap();
    h.kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

#[macros::async_test_all]
async fn start_refuses_a_submarine_whose_refund_timeout_has_passed() {
    // The fake lockups time out at block 200.
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            tip: 200,
            ..Default::default()
        },
    );
    let q = h
        .kaleido
        .quote(submarine_request(&fresh_invoice()))
        .await
        .unwrap()
        .quote()
        .unwrap();
    let err = h
        .kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::LockupMismatch);
    assert!(h.store.list().await.unwrap().is_empty());
}

#[test]
fn a_mainnet_submarine_refund_waits_at_most_fourteen_days() {
    let response = |timeout: u64| -> CreateSubmarineResponse {
        serde_json::from_value(serde_json::json!({
            "acceptZeroConf": false,
            "address": "bc1qlockup",
            "bip21": "bitcoin:bc1qlockup?amount=0.000502",
            "claimPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "expectedAmount": 50_200,
            "id": "sub-1",
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "timeoutBlockHeight": timeout,
        }))
        .unwrap()
    };
    let mainnet = ChainKind::Bitcoin(BitcoinChain::Bitcoin);
    let signet = ChainKind::Bitcoin(BitcoinChain::BitcoinSignet);
    let tip = 1_000;
    assert!(submarine_refund_timeout(Network::Mainnet, mainnet, &response(1_288), tip).is_ok());
    assert!(
        submarine_refund_timeout(Network::Mainnet, mainnet, &response(1_000 + 2_017), tip).is_err()
    );
    assert!(submarine_refund_timeout(Network::Mainnet, mainnet, &response(1_000), tip).is_err());
    // Mutinynet's short blocks: only a timeout behind the tip is refused.
    assert!(
        submarine_refund_timeout(Network::Signet, signet, &response(1_000 + 2_880), tip).is_ok()
    );
    assert!(submarine_refund_timeout(Network::Signet, signet, &response(1_000), tip).is_err());
}

#[macros::async_test_all]
async fn watch_waits_out_an_unreachable_maker_and_an_immature_refund() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            refund_confirms_on: Some(1),
            refund_failures: Mutex::new(1),
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    h.maker.script(&[
        "!down",
        "transaction.mempool",
        "!down",
        "invoice.failedToPay",
    ]);
    let mut seen = vec![];
    let err = swap.watch(|p| seen.push(p)).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed, "{}", err.message);
    assert_eq!(
        seen,
        vec![
            SwapPhase::Funded,
            SwapPhase::Refundable,
            SwapPhase::Refunding,
            SwapPhase::Refunded
        ]
    );
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);

    // The fake maker assigns every submarine the same id. Use a fresh
    // store for this independent terminal error case.
    let h = harness();
    let other = started_submarine(&h).await;
    h.maker.unknown_ids.lock().unwrap().push(other.id());
    let err = other.watch(|_| {}).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
}

#[macros::async_test_all]
async fn watch_ends_on_a_refund_that_will_fail_every_time() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            refund_failures: Mutex::new(u32::MAX),
            refund_failures_permanent: true,
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    h.maker
        .script(&["transaction.mempool", "invoice.failedToPay"]);
    let err = swap.watch(|_| {}).await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed, "{}", err.message);
    assert_eq!(swap.phase(), SwapPhase::Refundable);
    assert_eq!(*h.flows.refund_failures.lock().unwrap(), u32::MAX - 1);
}

#[macros::async_test_all]
async fn a_reported_claim_does_not_settle_a_submarine_whose_lockup_is_untouched() {
    // The maker reports the claim; the chain shows the funds unspent.
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            lockup_funded: true,
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    h.maker.script(&["transaction.claimed"]);
    swap.tick().await.unwrap();
    assert_eq!(swap.phase(), SwapPhase::Claiming);
    assert!(h.flows.refund.lock().unwrap().is_empty());

    // Once a transaction spends the lockup, the report stands.
    *h.flows.spender.lock().unwrap() = Some(LockupSpender {
        txid: "claim".into(),
        pays_swap: false,
    });
    swap.tick().await.unwrap();
    assert_eq!(swap.phase(), SwapPhase::Settled);

    // A chain it cannot read settles nothing.
    let blind = harness();
    let swap = started_submarine(&blind).await;
    blind
        .flows
        .chain_down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    blind.maker.script(&["invoice.paid"]);
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
    assert_eq!(swap.phase(), SwapPhase::AwaitingFunding);
}

#[macros::async_test_all]
async fn a_reported_claim_that_never_reaches_the_chain_is_refunded_at_the_timeout() {
    let store = Arc::new(MemoryStore::new());
    let early = harness_with(store.clone(), FakeFlows::default());
    let id = started_submarine(&early).await.id();

    // The fake lockups time out at block 200.
    let h = harness_with(
        store,
        FakeFlows {
            lockup_funded: true,
            tip: 200,
            refund_confirms_on: Some(1),
            ..Default::default()
        },
    );
    let swap = h.kaleido.swap(&id).await.unwrap();
    h.maker.script(&["transaction.claimed"]);
    let mut seen = vec![];
    swap.watch(|p| seen.push(p)).await.unwrap_err();
    assert_eq!(
        seen,
        vec![
            SwapPhase::Refundable,
            SwapPhase::Refunding,
            SwapPhase::Refunded
        ]
    );
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
}

#[macros::async_test_all]
async fn refund_takes_back_funds_left_at_the_lockup_of_an_ended_swap() {
    for status in ["transaction.claimed", "swap.expired"] {
        let store = Arc::new(MemoryStore::new());
        let h = harness_with(store.clone(), FakeFlows::default());
        let swap = started_submarine(&h).await;
        h.maker.script(&[status]);
        swap.tick().await.unwrap();
        assert!(swap.phase().is_terminal(), "{status}");
        let err = swap.refund().await.unwrap_err();
        assert_eq!(err.code, SwapErrorCode::SwapFailed, "{status}");

        // The same record, read against a chain where funds sit unspent.
        let late = harness_with(
            store,
            FakeFlows {
                lockup_funded: true,
                ..Default::default()
            },
        );
        let swap = late.kaleido.swap(&swap.id()).await.unwrap();
        let record = swap.refund().await.unwrap();
        assert_eq!(record.phase, SwapPhase::Refunding, "{status}");
        assert_eq!(late.flows.refund.lock().unwrap().len(), 1, "{status}");

        // A lockup something already spends is left alone.
        let spent = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                lockup_funded: true,
                spender: Mutex::new(Some(LockupSpender {
                    txid: "claim".into(),
                    pays_swap: false,
                })),
                ..Default::default()
            },
        );
        let swap = started_submarine(&spent).await;
        spent.maker.script(&[status]);
        swap.tick().await.ok();
        if swap.phase().is_terminal() {
            swap.refund().await.unwrap_err();
            assert!(spent.flows.refund.lock().unwrap().is_empty(), "{status}");
        }
    }
}

#[macros::async_test_all]
async fn an_expired_submarine_whose_lockup_holds_funds_is_refunded() {
    // No poll ever saw the funding: the app was not running between
    // funding and expiry. The chain says the lockup holds funds.
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            lockup_funded: true,
            refund_confirms_on: Some(1),
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    h.maker.script(&["swap.expired"]);
    let mut seen = vec![];
    swap.watch(|p| seen.push(p)).await.unwrap_err();
    assert_eq!(
        seen,
        vec![
            SwapPhase::Refundable,
            SwapPhase::Refunding,
            SwapPhase::Refunded
        ]
    );
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);

    // A chain it cannot read decides nothing: the swap is not failed.
    let blind = harness();
    let swap = started_submarine(&blind).await;
    blind
        .flows
        .chain_down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    blind.maker.script(&["swap.expired"]);
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
    assert_eq!(swap.phase(), SwapPhase::AwaitingFunding);
    assert!(blind.flows.refund.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn action_carries_the_quoted_zero_conf_limit_when_the_maker_accepts_zero_conf() {
    let h = harness();
    *h.maker.submarine_zero_conf.lock().unwrap() = true;
    let swap = started_submarine(&h).await;
    assert_eq!(swap.action().zero_conf_limit, Some(100_000));
    // The limit is part of the stored record, so a resumed handle has it.
    assert_eq!(
        h.kaleido
            .swap(&swap.id())
            .await
            .unwrap()
            .action()
            .zero_conf_limit,
        Some(100_000)
    );

    // A record written before the limit was kept still reads.
    let mut json = serde_json::to_value(swap.record()).unwrap();
    json["state"]
        .as_object_mut()
        .unwrap()
        .remove("zeroConfLimit");
    let old: SwapRecord = serde_json::from_value(json).unwrap();
    assert_eq!(old.action().zero_conf_limit, None);
}

#[macros::async_test_all]
async fn the_zero_conf_limit_kept_is_the_makers_not_the_quotes() {
    let h = harness();
    *h.maker.submarine_zero_conf.lock().unwrap() = true;
    let mut q = h
        .kaleido
        .quote(submarine_request(&fresh_invoice()))
        .await
        .unwrap()
        .quote()
        .unwrap();
    q.binding.zero_conf_limit = 5_000_000;
    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(swap.action().zero_conf_limit, Some(100_000));

    // Terms the maker no longer publishes are not started on.
    q.binding.pair_hash = "stale".into();
    let err = h
        .kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::QuoteExpired);
}

#[macros::async_test_all]
async fn action_passes_on_a_bip21_only_when_it_names_the_verified_funding() {
    for (bip21, passed) in [
        ("bitcoin:tb1qlockup?amount=0.000502", true),
        ("bitcoin:tb1qlockup?amount=0.000502&label=swap", true),
        ("BITCOIN:tb1qlockup?amount=.000502", true),
        ("bitcoin:tb1qlockup?amount=0.0005021", false),
        ("bitcoin:tb1qlockup?amount=0.000503", false),
        ("bitcoin:tb1qlockup", false),
        ("bitcoin:tb1qother?amount=0.000502", false),
        ("bitcoin:tb1qlockup?amount=0.000502&lightning=lntbs1", false),
        ("bitcoin:tb1qlockup?amount=0.000502&req-x=1", false),
        ("bitcoin:tb1qlockup?amount=0.0005&amount=0.000502", false),
        ("bitcoin:tb1qlockup?amount=0.000502&amount=0.0005", false),
        ("bitcoin:tb1qlockup?amount=0.000502&label=a&label=b", false),
        ("liquidtestnet:tb1qlockup?amount=0.000502", false),
        ("bitcoin:tb1qlockup?amount=5.02e-4", false),
        ("", false),
    ] {
        let h = harness();
        *h.maker.submarine_bip21.lock().unwrap() = Some(bip21.into());
        let swap = started_submarine(&h).await;
        assert_eq!(swap.action().bip21.is_some(), passed, "{bip21}");
    }
    // On Liquid the asset, when named, has to be L-BTC.
    let CreateResponse::BoltzSubmarine(mut r) =
        started_submarine(&harness()).await.record().state.response
    else {
        unreachable!()
    };
    let lbtc = LiquidChain::from(Network::Signet).bitcoin().to_string();
    r.bip21 = format!("liquidtestnet:tb1qlockup?amount=0.000502&assetid={lbtc}");
    assert!(checked_bip21(&Asset::BtcLiquid, Network::Signet, &r).is_some());
    r.bip21 = format!(
        "liquidtestnet:tb1qlockup?amount=0.000502&assetid={}",
        "ab".repeat(32)
    );
    assert!(checked_bip21(&Asset::BtcLiquid, Network::Signet, &r).is_none());

    assert_eq!(btc_decimal_to_sat("1"), Some(100_000_000));
    assert_eq!(btc_decimal_to_sat("0.00000001"), Some(1));
    assert_eq!(btc_decimal_to_sat("."), None);
    assert_eq!(btc_decimal_to_sat("-1"), None);
}

#[macros::async_test_all]
async fn submarine_expiry_before_funding_is_failed_not_refundable() {
    let h = harness();
    let q = h
        .kaleido
        .quote(submarine_request(&fresh_invoice()))
        .await
        .unwrap()
        .quote()
        .unwrap();
    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                refund_address: Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    h.maker.script(&["swap.created", "swap.expired"]);
    let mut seen = vec![];
    swap.watch(|p| seen.push(p)).await.unwrap_err();
    assert_eq!(seen, vec![SwapPhase::Failed]);
    assert!(h.flows.refund.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn resume_acts_once_and_reports_the_rest() {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    let q = reverse_quote(&first).await;
    first
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // A new process over the same store: the previous one never saw the lockup.
    let second = harness_with(store.clone(), FakeFlows::default());
    second.maker.script(&["transaction.confirmed"]);
    let report = second.kaleido.resume().await.unwrap();
    assert_eq!(report.resumed.len(), 1);
    assert_eq!(report.resumed[0].phase(), SwapPhase::Claiming);
    assert_eq!(second.flows.claim.lock().unwrap().len(), 1);
    assert_eq!(
        store
            .get("rev-1")
            .await
            .unwrap()
            .unwrap()
            .state
            .claim_txid
            .as_deref(),
        Some("claim-txid")
    );

    // A third pass sees the claim already broadcast and does not repeat
    // it: still unconfirmed, the swap is claiming; once in a block, settled.
    let third = harness_with(
        store.clone(),
        FakeFlows {
            claim_unconfirmed: true,
            on_chain: Mutex::new(vec!["claim-txid".into()]),
            ..Default::default()
        },
    );
    third
        .maker
        .script(&["transaction.confirmed", "invoice.settled"]);
    let again = third.kaleido.resume().await.unwrap();
    assert!(third.flows.claim.lock().unwrap().is_empty());
    assert_eq!(again.resumed.len(), 1);
    assert_eq!(
        third.kaleido.swap("rev-1").await.unwrap().phase(),
        SwapPhase::Claiming
    );
    let fourth = harness_with(
        store.clone(),
        FakeFlows {
            on_chain: Mutex::new(vec!["claim-txid".into()]),
            ..Default::default()
        },
    );
    fourth.maker.script(&["invoice.settled"]);
    let done = fourth.kaleido.resume().await.unwrap();
    assert!(fourth.flows.claim.lock().unwrap().is_empty());
    assert_eq!(done.settled.len(), 1);
    assert_eq!(done.settled[0].phase, SwapPhase::Settled);

    let quiet = third.kaleido.resume().await.unwrap();
    assert!(quiet.resumed.is_empty() && quiet.settled.is_empty() && quiet.errors.is_empty());
}

#[macros::async_test_all]
async fn handles_on_one_swap_take_turns_and_claim_once() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            claim_unconfirmed: true,
            ..Default::default()
        },
    );
    let q = reverse_quote(&h).await;
    let first = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let second = h.kaleido.swap(&first.id()).await.unwrap();
    h.maker.script(&["transaction.confirmed"]);
    let (a, b) = futures_util::future::join(first.tick(), second.tick()).await;
    a.unwrap();
    b.unwrap();
    assert_eq!(h.flows.claim.lock().unwrap().len(), 1, "claimed once");
    assert_eq!(first.phase(), SwapPhase::Claiming);
    assert_eq!(second.phase(), SwapPhase::Claiming);
    assert_eq!(
        second.record().state.claim_txid.as_deref(),
        Some("claim-txid")
    );

    // A handle that sat out the claim takes it up on its next tick and
    // reports the move to its own watcher.
    let third = h.kaleido.swap(&first.id()).await.unwrap();
    first.tick().await.unwrap();
    third.tick().await.unwrap();
    assert_eq!(h.flows.claim.lock().unwrap().len(), 1);
}

#[macros::async_test_all]
async fn handles_on_one_swap_refund_once() {
    let h = harness();
    let first = started_submarine(&h).await;
    let second = h.kaleido.swap(&first.id()).await.unwrap();
    h.maker.script(&["invoice.failedToPay"]);
    let (a, b) = futures_util::future::join(first.tick(), second.tick()).await;
    a.unwrap();
    b.unwrap();
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1, "refunded once");
    assert_eq!(second.phase(), SwapPhase::Refunding);
    // An explicit refund on a handle that has not ticked since does not
    // sign another.
    let stale = h.kaleido.swap(&first.id()).await.unwrap();
    let (c, d) = futures_util::future::join(first.refund(), stale.refund()).await;
    c.unwrap();
    d.unwrap();
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);

    // A lock lives as long as the last handle on its swap.
    drop((first, second, stale));
    let held = |id: &str| h.kaleido.env.swap_locks.lock().unwrap()[id].strong_count();
    assert_eq!(held("sub-1"), 0);
    let again = h.kaleido.swap("sub-1").await.unwrap();
    assert_eq!(held("sub-1"), 1);
    drop(again);
}

async fn started_reverse(h: &Harness) -> Swap {
    let q = reverse_quote(h).await;
    h.kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

/// Writes `id` back to `store` as a process that saved a signed claim
/// or refund and stopped before recording its broadcast would have.
async fn save_unrecorded(store: &MemoryStore, id: &str, phase: SwapPhase, kind: Spend) {
    let mut record = store.get(id).await.unwrap().unwrap();
    record.phase = phase;
    let tx = match kind {
        Spend::Claim => "claim",
        Spend::Refund => "refund",
    };
    *kind.pending(&mut record) = Some(SignedTx {
        txid: format!("{tx}-txid"),
        hex: format!("{tx}-hex"),
    });
    store.put(&record).await.unwrap();
}

#[macros::async_test_all]
async fn a_claim_is_saved_before_it_is_broadcast() {
    let h = harness();
    *h.flows.observe.lock().unwrap() = Some(h.store.clone());
    let swap = started_reverse(&h).await;
    h.maker.script(&["transaction.confirmed"]);
    let record = swap.tick().await.unwrap();
    assert_eq!(*h.flows.saved_before_broadcast.lock().unwrap(), vec![true]);
    assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(record.state.pending_claim, None);
    let stored = serde_json::to_value(h.store.get("rev-1").await.unwrap().unwrap()).unwrap();
    assert!(stored["state"].get("pendingClaim").is_none(), "{stored}");
}

#[macros::async_test_all]
async fn a_saved_claim_is_finished_on_the_next_tick_not_signed_again() {
    // The chain took the broadcast and already has it: rebroadcasting is
    // refused, and the chain's copy is what gets recorded.
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    started_reverse(&first).await;
    save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
    let second = harness_with(
        store.clone(),
        FakeFlows {
            broadcast_failures: Mutex::new(1),
            on_chain: Mutex::new(vec!["claim-txid".into()]),
            ..Default::default()
        },
    );
    second.maker.script(&["transaction.confirmed"]);
    let report = second.kaleido.resume().await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(
        second.flows.claim.lock().unwrap().is_empty(),
        "not re-signed"
    );
    let record = store.get("rev-1").await.unwrap().unwrap();
    assert_eq!(record.phase, SwapPhase::Claiming);
    assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(record.state.pending_claim, None);

    // The broadcast never happened: the saved claim is broadcast as is.
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    started_reverse(&first).await;
    save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
    let second = harness_with(store.clone(), FakeFlows::default());
    second.maker.script(&["transaction.confirmed"]);
    second.kaleido.resume().await.unwrap();
    assert!(
        second.flows.claim.lock().unwrap().is_empty(),
        "not re-signed"
    );
    assert_eq!(*second.flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
    assert_eq!(
        store
            .get("rev-1")
            .await
            .unwrap()
            .unwrap()
            .state
            .claim_txid
            .as_deref(),
        Some("claim-txid")
    );
}

/// A store holding a reverse swap the way a process leaves it when it
/// saved a signed claim and stopped before recording its broadcast, and
/// a second harness over it.
async fn with_unrecorded_claim(flows: FakeFlows) -> (Arc<MemoryStore>, Harness) {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    started_reverse(&first).await;
    save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
    let second = harness_with(store.clone(), flows);
    second.maker.script(&["transaction.confirmed"]);
    (store, second)
}

#[macros::async_test_all]
async fn a_saved_claim_is_kept_and_rebroadcast_after_a_refusal() {
    let (_, h) = with_unrecorded_claim(FakeFlows {
        broadcast_failures: Mutex::new(1),
        ..Default::default()
    })
    .await;
    let swap = h.kaleido.swap("rev-1").await.unwrap();
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed, "{}", err.message);
    assert!(swap.record().state.pending_claim.is_some(), "kept");
    assert!(
        swap.keeps_watching(&err),
        "the lockup is clear of its timeout"
    );
    swap.tick().await.unwrap();
    assert!(h.flows.claim.lock().unwrap().is_empty(), "not re-signed");
    assert_eq!(*h.flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
    assert_eq!(
        swap.record().state.claim_txid.as_deref(),
        Some("claim-txid")
    );

    // Close to the timeout, a claim whose preimage never left is not
    // sent; one whose preimage may be out is tried on.
    for started in [false, true] {
        let (store, late) = with_unrecorded_claim(FakeFlows {
            broadcast_failures: Mutex::new(1),
            tip: 140,
            ..Default::default()
        })
        .await;
        let mut record = store.get("rev-1").await.unwrap().unwrap();
        record.state.claim_started = started;
        store.put(&record).await.unwrap();
        let swap = late.kaleido.swap("rev-1").await.unwrap();
        let err = swap.tick().await.unwrap_err();
        assert_eq!(swap.keeps_watching(&err), started);
        assert_eq!(swap.record().state.pending_claim.is_some(), started);
        let refused = *late.flows.broadcast_failures.lock().unwrap() == 0;
        assert_eq!(refused, started, "sent only when it may be out");
    }
}

#[macros::test_all]
fn a_spend_is_ours_only_when_it_pays_nobody_else() {
    let pays = |outputs: &[&str]| {
        let outputs: Vec<String> = outputs.iter().map(|o| o.to_string()).collect();
        pays_only(&outputs, "0014aa")
    };
    assert!(pays(&["0014AA"]));
    assert!(pays(&["0014aa", ""]), "a Liquid fee output");
    assert!(!pays(&["0014aa", "0014bb"]));
    assert!(!pays(&["0014bb"]));
    assert!(!pays(&[""]));
    assert!(!pays(&[]));
}

#[macros::async_test_all]
async fn a_lockup_the_maker_took_settles_whatever_it_reports() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            spender: Mutex::new(Some(LockupSpender {
                txid: "maker-claim".into(),
                pays_swap: false,
            })),
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    h.maker.script(&["transaction.refunded"]);
    assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Settled);
}

#[macros::async_test_all]
async fn a_saved_claim_that_never_left_is_not_signed_anew_over_the_fee_cap() {
    let (store, h) = with_unrecorded_claim(FakeFlows {
        estimates: Mutex::new(Some(BTreeMap::from([(2, 50.0)]))),
        chain_down: true.into(),
        ..Default::default()
    })
    .await;
    let mut record = store.get("rev-1").await.unwrap().unwrap();
    record.to_asset = Asset::BtcOnchain;
    record.state.claim_fee_rate = Some(1.0);
    store.put(&record).await.unwrap();
    let swap = h.kaleido.swap("rev-1").await.unwrap();
    swap.tick().await.unwrap_err();
    assert!(h.flows.rates.lock().unwrap().is_empty(), "nothing signed");
    let err = swap
        .spend_fee_rate(Spend::Claim, &swap.record())
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::FeeTooHigh);
}

#[macros::async_test_all]
async fn past_the_timeout_an_unclaimed_reverse_swap_ends_unless_its_claim_is_on_chain() {
    for (pays_swap, ended) in [(None, true), (Some(false), true), (Some(true), false)] {
        let store = Arc::new(MemoryStore::new());
        let first = harness_with(store.clone(), FakeFlows::default());
        started_reverse(&first).await;
        let late = harness_with(
            store,
            FakeFlows {
                tip: 200,
                spender: Mutex::new(pays_swap.map(|pays_swap| LockupSpender {
                    txid: "spender".into(),
                    pays_swap,
                })),
                ..Default::default()
            },
        );
        late.maker.script(&["invoice.settled"]);
        let swap = late.kaleido.swap("rev-1").await.unwrap();
        let _ = swap.tick().await;
        let _ = swap.tick().await;
        assert_eq!(swap.phase() == SwapPhase::Failed, ended, "{pays_swap:?}");
        assert!(late.flows.claim.lock().unwrap().is_empty());
    }
}

#[macros::async_test_all]
async fn the_timeout_is_checked_only_when_the_status_moved_nothing() {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    started_reverse(&first).await;
    let flows = FakeFlows {
        tip: 200,
        ..Default::default()
    };
    let late = harness_with(store, flows);
    late.maker.script(&["transaction.mempool"]);
    let swap = late.kaleido.swap("rev-1").await.unwrap();
    assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Funded);
    assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Failed);
}

#[macros::async_test_all]
async fn missing_inputs_drop_a_saved_claim_only_after_a_look_at_the_lockup() {
    let missing = || Mutex::new(Some("bad-txns-inputs-missingorspent".to_string()));

    // Nothing spends the lockup: the next attempt signs afresh.
    let (_, h) = with_unrecorded_claim(FakeFlows {
        lockup_funded: true,
        broadcast_failures: Mutex::new(1),
        broadcast_refusal: missing(),
        ..Default::default()
    })
    .await;
    let swap = h.kaleido.swap("rev-1").await.unwrap();
    swap.tick().await.unwrap_err();
    assert_eq!(swap.record().state.pending_claim, None, "dropped");
    swap.tick().await.unwrap();
    assert_eq!(h.flows.claim.lock().unwrap().len(), 1, "signed afresh");
    assert_eq!(
        swap.record().state.claim_txid.as_deref(),
        Some("claim-txid")
    );

    // A spend paying this swap is its claim, whatever its txid.
    let (_, h) = with_unrecorded_claim(FakeFlows {
        broadcast_failures: Mutex::new(1),
        broadcast_refusal: missing(),
        spender: Mutex::new(Some(LockupSpender {
            txid: "earlier-claim".into(),
            pays_swap: true,
        })),
        ..Default::default()
    })
    .await;
    let record = h.kaleido.swap("rev-1").await.unwrap().tick().await.unwrap();
    assert_eq!(record.phase, SwapPhase::Claiming);
    assert_eq!(record.state.claim_txid.as_deref(), Some("earlier-claim"));
    assert_eq!(record.state.pending_claim, None);
    assert!(h.flows.claim.lock().unwrap().is_empty());

    // Any other spend ends the attempt without signing again.
    let (_, h) = with_unrecorded_claim(FakeFlows {
        broadcast_failures: Mutex::new(1),
        broadcast_refusal: missing(),
        spender: Mutex::new(Some(LockupSpender {
            txid: "other".into(),
            pays_swap: false,
        })),
        ..Default::default()
    })
    .await;
    let swap = h.kaleido.swap("rev-1").await.unwrap();
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
    assert!(!swap.keeps_watching(&err));
    assert_eq!(swap.record().state.pending_claim, None);
    assert_eq!(swap.record().state.claim_txid, None);
    assert!(h.flows.claim.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn a_saved_refund_is_kept_after_a_refusal() {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    let id = started_submarine(&first).await.id();
    save_unrecorded(&store, &id, SwapPhase::Refundable, Spend::Refund).await;
    let h = harness_with(
        store.clone(),
        FakeFlows {
            broadcast_failures: Mutex::new(1),
            broadcast_refusal: Mutex::new(Some("connection reset".into())),
            ..Default::default()
        },
    );
    let swap = h.kaleido.swap(&id).await.unwrap();
    let err = swap.refund().await.unwrap_err();
    assert!(swap.record().state.pending_refund.is_some(), "kept");
    assert!(
        !swap.keeps_watching(&err),
        "a generic error is not transient"
    );
    let record = swap.refund().await.unwrap();
    assert_eq!(record.state.refund_txid.as_deref(), Some("refund-txid"));
    assert!(h.flows.refund.lock().unwrap().is_empty(), "not re-signed");
}

#[macros::async_test_all]
async fn an_ended_swap_broadcasts_nothing_it_saved() {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    let id = started_submarine(&first).await.id();
    save_unrecorded(&store, &id, SwapPhase::Failed, Spend::Refund).await;
    let h = harness_with(store.clone(), FakeFlows::default());
    let err = h
        .kaleido
        .swap(&id)
        .await
        .unwrap()
        .refund()
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
    assert!(h.flows.broadcasts.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn a_saved_claim_is_broadcast_whatever_the_maker_reports() {
    for status in [
        "invoice.settled",
        "transaction.claim.pending",
        "swap.expired",
    ] {
        let (store, h) = with_unrecorded_claim(FakeFlows {
            claim_unconfirmed: true,
            ..Default::default()
        })
        .await;
        h.maker.script(&[status]);
        let record = h.kaleido.swap("rev-1").await.unwrap().tick().await.unwrap();
        assert_eq!(record.phase, SwapPhase::Claiming, "{status}");
        assert_eq!(*h.flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
        let stored = store.get("rev-1").await.unwrap().unwrap();
        assert_eq!(stored.state.claim_txid.as_deref(), Some("claim-txid"));
        assert_eq!(stored.state.pending_claim, None);
    }
}

#[macros::async_test_all]
async fn a_reverse_swap_settles_on_its_own_confirmed_claim_not_the_makers_word() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            claim_unconfirmed: true,
            ..Default::default()
        },
    );
    let swap = started_reverse(&h).await;
    h.maker
        .script(&["transaction.confirmed", "invoice.settled"]);
    assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Claiming);
    // The maker reports the payment taken; our claim is not in a block.
    let record = swap.tick().await.unwrap();
    assert_eq!(record.phase, SwapPhase::Claiming);
    assert_eq!(record.raw_status, "invoice.settled");
    assert_eq!(h.flows.claim.lock().unwrap().len(), 1, "not signed again");
}

#[macros::async_test_all]
async fn a_claim_that_fails_to_build_is_retried_after_the_maker_reports_it_settled() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            claim_failures: Mutex::new(1),
            lockup_funded: true,
            ..Default::default()
        },
    );
    let swap = started_reverse(&h).await;
    h.maker
        .script(&["transaction.confirmed", "invoice.settled"]);
    let err = swap.tick().await.unwrap_err();
    assert!(swap.keeps_watching(&err), "{}", err.message);
    assert!(swap.record().state.claim_started);
    let done = swap.settled().await.unwrap();
    assert_eq!(done.phase, SwapPhase::Settled);
    assert_eq!(done.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(h.flows.claim.lock().unwrap().len(), 1);
}

#[macros::async_test_all]
async fn an_unclaimed_lockup_is_claimed_when_the_maker_reports_it_taken() {
    for status in ["transaction.claim.pending", "invoice.settled"] {
        let h = harness_with(
            Arc::new(MemoryStore::new()),
            FakeFlows {
                lockup_funded: true,
                ..Default::default()
            },
        );
        let swap = started_reverse(&h).await;
        h.maker.script(&[status]);
        let record = swap.tick().await.unwrap();
        assert_eq!(record.phase, SwapPhase::Claiming, "{status}");
        assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    }
}

#[macros::async_test_all]
async fn a_started_claim_goes_on_while_the_maker_is_unreachable() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            claim_failures: Mutex::new(1),
            lockup_funded: true,
            ..Default::default()
        },
    );
    let swap = started_reverse(&h).await;
    h.maker.script(&["transaction.confirmed", "!down"]);
    swap.tick().await.unwrap_err();
    let record = swap.tick().await.unwrap();
    assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Settled);
}

#[macros::async_test_all]
async fn a_lockup_spent_by_anything_else_fails_a_started_claim() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            claim_failures: Mutex::new(1),
            spender: Mutex::new(Some(LockupSpender {
                txid: "maker-refund".into(),
                pays_swap: false,
            })),
            ..Default::default()
        },
    );
    let swap = started_reverse(&h).await;
    h.maker
        .script(&["transaction.confirmed", "transaction.refunded"]);
    swap.tick().await.unwrap_err();
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapFailed);
    assert_eq!(swap.record().phase, SwapPhase::Failed);
}

#[macros::test_all]
fn broadcast_refusals_are_permanent_unless_a_timelock_is_not_final() {
    assert!(!spend_error_is_transient(&Error::Esplora(
        "Broadcast rejected (400 Bad Request): min relay fee not met".into()
    )));
    assert!(spend_error_is_transient(&Error::Esplora(
        "Broadcast rejected (400 Bad Request): non-final".into()
    )));
    assert!(spend_error_is_transient(&Error::Esplora(
        "Broadcast rejected (503 Service Unavailable): busy".into()
    )));
    assert!(spend_error_is_transient(&Error::Esplora(
        "error sending request".into()
    )));
    assert!(inputs_missing_or_spent(&Error::Esplora(
        "Broadcast rejected (400 Bad Request): bad-txns-inputs-missingorspent".into()
    )));
    assert!(!inputs_missing_or_spent(&Error::Generic(
        "broadcast refused".into()
    )));
}

#[macros::async_test_all]
async fn a_saved_claim_the_chain_cannot_be_asked_about_is_kept() {
    // A chain it cannot read decides nothing: the saved claim is kept.
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    started_reverse(&first).await;
    save_unrecorded(&store, "rev-1", SwapPhase::Locked, Spend::Claim).await;
    let blind = harness_with(
        store.clone(),
        FakeFlows {
            broadcast_failures: Mutex::new(1),
            chain_down: true.into(),
            ..Default::default()
        },
    );
    blind.maker.script(&["transaction.confirmed"]);
    let err = blind
        .kaleido
        .swap("rev-1")
        .await
        .unwrap()
        .tick()
        .await
        .unwrap_err();
    assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
    assert!(store
        .get("rev-1")
        .await
        .unwrap()
        .unwrap()
        .state
        .pending_claim
        .is_some());
    assert!(blind.flows.claim.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn a_saved_refund_is_finished_not_signed_again() {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    let id = started_submarine(&first).await.id();
    save_unrecorded(&store, &id, SwapPhase::Refundable, Spend::Refund).await;

    // Asked for explicitly…
    let second = harness_with(store.clone(), FakeFlows::default());
    let record = second
        .kaleido
        .swap(&id)
        .await
        .unwrap()
        .refund()
        .await
        .unwrap();
    assert_eq!(record.phase, SwapPhase::Refunding);
    assert_eq!(record.state.refund_txid.as_deref(), Some("refund-txid"));
    assert!(
        second.flows.refund.lock().unwrap().is_empty(),
        "not re-signed"
    );

    // …or by the driver.
    save_unrecorded(&store, &id, SwapPhase::Refundable, Spend::Refund).await;
    let mut record = store.get(&id).await.unwrap().unwrap();
    record.state.refund_txid = None;
    store.put(&record).await.unwrap();
    let third = harness_with(store.clone(), FakeFlows::default());
    third.maker.script(&["invoice.failedToPay"]);
    let record = third.kaleido.swap(&id).await.unwrap().tick().await.unwrap();
    assert_eq!(record.phase, SwapPhase::Refunding);
    assert_eq!(record.raw_status, "invoice.failedToPay");
    assert!(
        third.flows.refund.lock().unwrap().is_empty(),
        "not re-signed"
    );
    assert_eq!(*third.flows.broadcasts.lock().unwrap(), vec!["refund-txid"]);
}

/// A store whose reads fail a set number of times before they work.
struct FlakyStore {
    inner: MemoryStore,
    failing_gets: Mutex<u32>,
    /// Records holding a signed claim are not written.
    refuse_claims: bool,
}

#[macros::async_trait]
impl SwapStore for FlakyStore {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError> {
        {
            let mut failing = self.failing_gets.lock().unwrap();
            if *failing > 0 {
                *failing -= 1;
                return Err(SwapError::new(SwapErrorCode::StoreFailed, "busy"));
            }
        }
        self.inner.get(id).await
    }
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError> {
        self.inner.create(record).await
    }
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError> {
        if self.refuse_claims && record.state.pending_claim.is_some() {
            return Err(SwapError::new(SwapErrorCode::StoreFailed, "full"));
        }
        self.inner.put(record).await
    }
    async fn list(&self) -> Result<Vec<SwapRecord>, SwapError> {
        self.inner.list().await
    }
    async fn next_index(&self) -> Result<u64, SwapError> {
        self.inner.next_index().await
    }
}

async fn reverse_over(
    store: Arc<FlakyStore>,
    maker: Arc<FakeMaker>,
    flows: Arc<FakeFlows>,
) -> Swap {
    let kaleido = KaleidoSwap::with_seams(
        KaleidoSwapOptions {
            network: Network::Signet,
            store,
            signer: Arc::new(FakeSigner::default()),
            maker_url: None,
            api_key: None,
            bitcoin_esplora_url: None,
            liquid_esplora_url: None,
            poll_interval: Some(Duration::from_millis(1)),
            fee_sat_per_vb: None,
            fee_policy: None,
            quote_ttl: None,
            maker_timeout: None,
            reverse_timeout_headroom: None,
        },
        "https://maker.example/v2".into(),
        maker,
        flows,
    )
    .unwrap();
    let q = kaleido
        .quote(reverse_request(50_000))
        .await
        .unwrap()
        .quote()
        .unwrap();
    kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

#[macros::async_test_all]
async fn watch_waits_out_a_store_it_cannot_read() {
    let store = Arc::new(FlakyStore {
        inner: MemoryStore::new(),
        failing_gets: Mutex::new(0),
        refuse_claims: false,
    });
    let maker = Arc::new(FakeMaker::default());
    let flows = Arc::new(FakeFlows::default());
    let swap = reverse_over(store.clone(), maker.clone(), flows).await;
    *store.failing_gets.lock().unwrap() = 2;
    maker.script(&["transaction.confirmed", "invoice.settled"]);
    let done = swap.settled().await.unwrap();
    assert_eq!(done.phase, SwapPhase::Settled);
}

#[macros::async_test_all]
async fn a_store_that_cannot_save_a_claim_under_way_does_not_hold_it_back() {
    let store = Arc::new(FlakyStore {
        inner: MemoryStore::new(),
        failing_gets: Mutex::new(0),
        refuse_claims: true,
    });
    let maker = Arc::new(FakeMaker::default());
    let flows = Arc::new(FakeFlows::default());
    let swap = reverse_over(store, maker.clone(), flows.clone()).await;
    maker.script(&["transaction.confirmed"]);
    swap.tick().await.unwrap();
    assert_eq!(*flows.broadcasts.lock().unwrap(), vec!["claim-txid"]);
    assert_eq!(
        swap.record().state.claim_txid.as_deref(),
        Some("claim-txid")
    );
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use crate::util::http_stub::stub_esplora;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[macros::async_test]
async fn default_flows_ask_the_chain_for_the_transaction_itself() {
    let lockup = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
    let refund = "tb1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q0sl5k7";
    let script = |a: &str| {
        a.parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
            .unwrap()
            .assume_checked()
            .script_pubkey()
            .to_hex_string()
    };
    let (known, unknown) = ("aa".repeat(32), "bb".repeat(32));
    let (ours, theirs) = ("cc".repeat(32), "dd".repeat(32));
    let deposit = "ee".repeat(32);
    let out = |address: &str| {
        serde_json::json!({
            "scriptpubkey": script(address),
            "scriptpubkey_address": address,
            "value": 1_000,
        })
    };
    let vin = |txid: &str, script: &str| {
        serde_json::json!([
            {"txid": txid, "vout": 0, "prevout": {"scriptpubkey": script}}
        ])
    };
    let (mined, waiting) = (
        serde_json::json!({"confirmed": true, "block_height": 1}),
        serde_json::json!({"confirmed": false}),
    );
    let history = serde_json::json!([
        {"txid": theirs, "status": mined, "vin": vin(&known, "0014ff"),
         "vout": [out(lockup)]},
        {"txid": deposit, "status": mined, "vin": vin(&known, "0014ff"),
         "vout": [out(lockup)]},
        {"txid": ours, "status": waiting, "vin": vin(&deposit, &script(lockup)),
         "vout": [out(refund)]},
    ]);
    // Esplora answers an unknown txid as unconfirmed on `/status` and
    // unspent on `/outspend`; only `/tx/:txid` says it does not know it.
    let base = stub_esplora(vec![
        (format!("/tx/{known}"), 200, "00".into()),
        (
            format!("/tx/{unknown}/status"),
            200,
            r#"{"confirmed":false}"#.into(),
        ),
        (
            format!("/tx/{unknown}/outspend/0"),
            200,
            r#"{"spent":false}"#.into(),
        ),
        (format!("/address/{lockup}/txs"), 200, history.to_string()),
        (
            "/fee-estimates".into(),
            200,
            r#"{"1": 21.5, "2": 14, "144": 1.2}"#.into(),
        ),
    ]);
    let flows = DefaultFlows::new(
        Arc::new(BoltzApiClientV2::new(base.clone(), None).unwrap()),
        EsploraBitcoinClient::new(BitcoinChain::BitcoinSignet, &base, 5),
        EsploraLiquidClient::new(LiquidChain::LiquidTestnet, &base, 5),
    );
    let mut record = started_submarine(&harness()).await.record();
    if let CreateResponse::BoltzSubmarine(r) = &mut record.state.response {
        r.address = lockup.into();
    }
    record.state.refund_address = Some(refund.into());
    assert_eq!(
        flows.fee_estimates(&record).await.unwrap(),
        BTreeMap::from([(1, 21.5), (2, 14.0), (144, 1.2)])
    );
    let signed = |txid: &str| SignedTx {
        txid: txid.into(),
        hex: String::new(),
    };
    assert!(flows.tx_seen(&record, &signed(&known)).await.unwrap());
    assert!(!flows.tx_seen(&record, &signed(&unknown)).await.unwrap());
    assert_eq!(
        flows.lockup_spender(&record).await.unwrap(),
        Some(LockupSpender {
            txid: ours,
            pays_swap: true
        })
    );
    // One deposit is refunded in the mempool, which the output list does
    // not show; the other is still there.
    assert_eq!(
        flows.lockup_outputs(&record).await.unwrap(),
        LockupOutputs {
            left: true,
            taken: false
        }
    );
    record.state.refund_address = None;
    assert!(flows.lockup_outputs(&record).await.unwrap().taken);
    assert_eq!(
        flows
            .lockup_spender(&record)
            .await
            .unwrap()
            .map(|s| s.pays_swap),
        Some(false)
    );
}

/// A cooperative refund that fails before the timelock matures does not
/// fall back to the script path: that refund could not confirm yet, and
/// once saved it would be rebroadcast in place of the next cooperative
/// attempt.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[macros::async_test]
async fn the_script_path_refund_waits_for_the_timelock() {
    let mut record = started_submarine(&harness()).await.record();
    let CreateResponse::BoltzSubmarine(r) = &mut record.state.response else {
        unreachable!()
    };
    r.timeout_block_height = 1_000;

    let flows_at = |tip: u32| {
        let base = stub_esplora(vec![("/blocks/tip/height".into(), 200, tip.to_string())]);
        DefaultFlows::new(
            Arc::new(BoltzApiClientV2::new(base.clone(), None).unwrap()),
            EsploraBitcoinClient::new(BitcoinChain::BitcoinSignet, &base, 5),
            EsploraLiquidClient::new(LiquidChain::LiquidTestnet, &base, 5),
        )
    };
    let refused = Error::Protocol("No Bitcoin UTXO detected for this script".into());

    let early = flows_at(999)
        .script_refund_open(&record, &refused)
        .await
        .unwrap_err();
    assert!(matches!(early, Error::Locktime(_)), "{early:?}");
    assert!(early.message().contains("No Bitcoin UTXO detected"));
    // A refund that has to wait is retried, not given up on.
    assert!(spend_error_is_transient(&early));

    flows_at(1_000)
        .script_refund_open(&record, &refused)
        .await
        .unwrap();
}

#[macros::test_all]
fn the_fee_rate_is_the_targets_estimate_held_within_the_chain_bounds() {
    let rules = FeeRules::new(None, None).unwrap();
    let estimates = BTreeMap::from([(1, 20.0), (2, 12.0), (6, 5.0)]);
    assert_eq!(rules.rate_from(&estimates, false), 12.0);
    let at = |target| {
        FeeRules::new(
            None,
            Some(FeePolicy {
                target_blocks: Some(target),
                ..Default::default()
            }),
        )
        .unwrap()
        .rate_from(&estimates, false)
    };
    assert_eq!(at(1), 20.0);
    assert_eq!(at(4), 12.0, "the nearest target at or below");
    assert_eq!(at(1008), 5.0);
    let sparse = BTreeMap::from([(6, 5.0)]);
    assert_eq!(rules.rate_from(&sparse, false), 5.0, "the smallest it has");
    assert_eq!(rules.rate_from(&BTreeMap::new(), false), 1.0, "the floor");
    assert_eq!(rules.rate_from(&BTreeMap::new(), true), 0.1);
    assert_eq!(rules.rate_from(&BTreeMap::from([(2, 0.01)]), true), 0.1);
    assert_eq!(rules.rate_from(&BTreeMap::from([(2, 0.5)]), false), 1.0);
    assert_eq!(
        rules.rate_from(&BTreeMap::from([(2, 9000.0)]), false),
        500.0
    );
    assert_eq!(rules.rate_from(&BTreeMap::from([(2, 3.0)]), true), 1.0);
}

#[macros::test_all]
fn fee_options_that_cannot_be_used_are_refused() {
    for fixed in [0.0, -1.0, 0.05, f64::NAN, f64::INFINITY] {
        assert!(FeeRules::new(Some(fixed), None).is_err(), "{fixed}");
    }
    for policy in [
        FeePolicy {
            target_blocks: Some(0),
            ..Default::default()
        },
        FeePolicy {
            bitcoin_min_sat_per_vb: Some(10.0),
            bitcoin_max_sat_per_vb: Some(5.0),
            ..Default::default()
        },
        FeePolicy {
            liquid_min_sat_per_vb: Some(2.0),
            ..Default::default()
        },
        FeePolicy {
            liquid_max_sat_per_vb: Some(0.0),
            ..Default::default()
        },
        FeePolicy {
            max_fee_percent: Some(0.0),
            ..Default::default()
        },
        FeePolicy {
            max_fee_percent: Some(150.0),
            ..Default::default()
        },
    ] {
        let err = FeeRules::new(None, Some(policy)).unwrap_err();
        assert_eq!(err.code, SwapErrorCode::InvalidAmount, "{policy:?}");
    }
    let err = harness_with_options(Arc::new(MemoryStore::new()), FakeFlows::default(), |o| {
        o.fee_sat_per_vb = Some(0.0)
    })
    .err()
    .unwrap();
    assert_eq!(err.code, SwapErrorCode::InvalidAmount);
    assert_eq!(
        serde_json::from_value::<FeePolicy>(serde_json::json!({
            "targetBlocks": 3, "maxFeePercent": 5
        }))
        .unwrap(),
        FeePolicy {
            target_blocks: Some(3),
            max_fee_percent: Some(5.0),
            ..Default::default()
        }
    );
    assert!(serde_json::from_value::<FeePolicy>(serde_json::json!({"target": 3})).is_err());
}

#[macros::async_test_all]
async fn claims_and_refunds_are_signed_at_the_chains_estimate() {
    // The reverse swap claims on Liquid: the 2-block estimate, 0.3.
    let h = harness();
    let swap = started_reverse(&h).await;
    h.maker.script(&["transaction.confirmed"]);
    swap.tick().await.unwrap();
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.3]);

    // The submarine swap refunds on Bitcoin, where 0.3 is under the floor.
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            lockup_funded: true,
            ..Default::default()
        },
    );
    let swap = started_submarine(&h).await;
    h.maker.script(&["swap.expired"]);
    swap.tick().await.unwrap();
    assert_eq!(h.flows.refund.lock().unwrap().len(), 1);
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![1.0]);
}

#[macros::async_test_all]
async fn a_fixed_fee_rate_is_used_without_reading_an_estimate() {
    let flows = FakeFlows {
        estimates_down: true.into(),
        ..Default::default()
    };
    let h = harness_with_options(Arc::new(MemoryStore::new()), flows, |o| {
        o.fee_sat_per_vb = Some(2.0)
    })
    .unwrap();
    let swap = started_reverse(&h).await;
    h.maker.script(&["transaction.confirmed"]);
    let record = swap.tick().await.unwrap();
    assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![2.0]);

    // A fixed rate under the chain's floor is raised to it: 0.5 is
    // accepted for Liquid, and a Bitcoin refund is signed at 1.
    let flows = FakeFlows {
        estimates_down: true.into(),
        lockup_funded: true,
        ..Default::default()
    };
    let h = harness_with_options(Arc::new(MemoryStore::new()), flows, |o| {
        o.fee_sat_per_vb = Some(0.5)
    })
    .unwrap();
    let swap = started_submarine(&h).await;
    h.maker.script(&["swap.expired"]);
    swap.tick().await.unwrap();
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![1.0]);
}

#[macros::async_test_all]
async fn an_unreadable_fee_estimate_signs_nothing_and_is_waited_out() {
    let h = harness();
    let swap = started_reverse(&h).await;
    h.flows
        .estimates_down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.maker.script(&["transaction.confirmed"]);
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::ChainUnreachable);
    assert!(swap.keeps_watching(&err));
    let record = h.store.get("rev-1").await.unwrap().unwrap();
    assert!(!record.state.claim_started, "nothing was handed out");
    assert!(h.flows.claim.lock().unwrap().is_empty());
    assert!(h.flows.rates.lock().unwrap().is_empty());
}

#[macros::async_test_all]
async fn a_claim_whose_fee_would_eat_the_lockup_is_not_started_until_fees_fall() {
    let h = harness_with_options(Arc::new(MemoryStore::new()), FakeFlows::default(), |o| {
        o.fee_policy = Some(FeePolicy {
            liquid_max_sat_per_vb: Some(100.0),
            ..Default::default()
        })
    })
    .unwrap();
    let swap = started_reverse(&h).await;
    *h.flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 50.0)]));
    h.maker.script(&["transaction.confirmed"]);
    // 193 vB at 50 sat/vB is 9650 sat, over 10% of the 49 450 sat lockup.
    let err = swap.tick().await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::FeeTooHigh, "{err:?}");
    assert!(swap.keeps_watching(&err));
    let record = h.store.get("rev-1").await.unwrap().unwrap();
    assert!(!record.state.claim_started);
    assert!(h.flows.rates.lock().unwrap().is_empty());

    *h.flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 20.0)]));
    let record = swap.tick().await.unwrap();
    assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![20.0]);
}

/// Starts a reverse swap over `flows` whose claim is already under way,
/// with `recorded` as the rate its first attempt passed the cap with.
async fn under_way_claim(flows: FakeFlows, recorded: Option<f64>) -> (Harness, Swap) {
    use std::sync::atomic::Ordering;
    let flows = FakeFlows {
        lockup_funded: true,
        ..flows
    };
    // The swap starts at ordinary rates.
    let estimates = flows.estimates.lock().unwrap().take();
    let down = flows.estimates_down.swap(false, Ordering::Relaxed);
    let h = harness_with_options(Arc::new(MemoryStore::new()), flows, |o| {
        o.fee_policy = Some(FeePolicy {
            liquid_max_sat_per_vb: Some(1000.0),
            ..Default::default()
        })
    })
    .unwrap();
    let swap = started_reverse(&h).await;
    *h.flows.estimates.lock().unwrap() = estimates;
    h.flows.estimates_down.store(down, Ordering::Relaxed);
    let mut record = h.store.get("rev-1").await.unwrap().unwrap();
    record.state.claim_started = true;
    record.state.claim_fee_rate = recorded;
    h.store.put(&record).await.unwrap();
    h.maker.script(&["transaction.confirmed"]);
    (h, swap)
}

#[macros::async_test_all]
async fn a_claim_already_under_way_is_signed_within_a_looser_cap() {
    // 50% of the 49 450 sat lockup at the 193 vB the cap prices a Liquid
    // spend at.
    let capped = 49_450.0 * 0.5 / 193.0;

    // Over the policy's cap, but under way: signed, held to the looser one.
    let flows = FakeFlows::default();
    *flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 1000.0)]));
    let (h, swap) = under_way_claim(flows, Some(0.3)).await;
    let record = swap.tick().await.unwrap();
    assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![capped]);

    // Never below the rate the first attempt was signed at.
    let (h, swap) = under_way_claim(FakeFlows::default(), Some(0.8)).await;
    swap.tick().await.unwrap();
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.8]);

    // An unreadable estimate gives the recorded rate…
    let down = || FakeFlows {
        estimates_down: true.into(),
        ..Default::default()
    };
    let (h, swap) = under_way_claim(down(), Some(0.8)).await;
    swap.tick().await.unwrap();
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.8]);

    // …or, with none recorded, the ceiling, still under the looser cap.
    let (h, swap) = under_way_claim(down(), None).await;
    let record = swap.tick().await.unwrap();
    assert_eq!(record.state.claim_txid.as_deref(), Some("claim-txid"));
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![capped]);
}

#[macros::async_test_all]
async fn the_first_claim_attempt_records_its_rate() {
    let h = harness_with(
        Arc::new(MemoryStore::new()),
        FakeFlows {
            claim_failures: Mutex::new(1),
            lockup_funded: true,
            ..Default::default()
        },
    );
    let swap = started_reverse(&h).await;
    h.maker.script(&["transaction.confirmed"]);
    swap.tick().await.unwrap_err();
    let record = h.store.get("rev-1").await.unwrap().unwrap();
    assert!(record.state.claim_started);
    assert_eq!(record.state.claim_fee_rate, Some(0.3));
    // The claim that got signed moves it.
    *h.flows.estimates.lock().unwrap() = Some(BTreeMap::from([(2, 0.5)]));
    swap.tick().await.unwrap();
    let record = h.store.get("rev-1").await.unwrap().unwrap();
    assert_eq!(record.state.claim_fee_rate, Some(0.5));
    assert_eq!(*h.flows.rates.lock().unwrap(), vec![0.3, 0.5]);
}

#[macros::async_test_all]
async fn unknown_ids_are_coded() {
    let err = harness().kaleido.swap("nope").await.unwrap_err();
    assert_eq!(err.code, SwapErrorCode::SwapNotFound);
}

#[macros::test_all]
fn assets_round_trip_and_plain_ids_are_checked() {
    let rgb = "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd";
    for (asset, wire, code) in [
        (Asset::BtcOnchain, "bitcoin:BTC".to_string(), "BTC_L1"),
        (Asset::BtcLightning, "lightning:BTC".into(), "BTC_LN"),
        (Asset::BtcLiquid, "liquid:BTC".into(), "BTC_LIQUID"),
        (Asset::UsdtLiquid, "liquid:USDT".into(), "LIQUID_ASSET"),
        (Asset::BtcArkade, "arkade:BTC".into(), "BTC_ARKADE"),
        (Asset::BtcSpark, "spark:BTC".into(), "BTC_SPARK"),
        (
            Asset::RgbOnchain {
                contract_id: rgb.into(),
            },
            format!("bitcoin:{rgb}"),
            "RGB_L1",
        ),
        (
            Asset::RgbLightning {
                contract_id: rgb.into(),
            },
            format!("lightning:{rgb}"),
            "RGB_LN",
        ),
        (
            Asset::SparkToken {
                token_id: "btkn1qtoken".into(),
            },
            "spark:btkn1qtoken".into(),
            "SPARK_SPARK",
        ),
    ] {
        assert_eq!(wire.parse::<Asset>().unwrap(), asset);
        assert_eq!(serde_json::to_value(&asset).unwrap(), wire.as_str());
        assert_eq!(asset.code(), code);
    }
    for bad in [
        "nope",
        "bitcoin:ETH",
        "bitcoin:rgb:",
        "liquid:rgb:x",
        "spark:",
    ] {
        assert!(bad.parse::<Asset>().is_err(), "{bad}");
    }
    assert!(is_plain_id("01M64CAVBFK6T58RWS72GK6AHV"));
    for bad in ["../x", "a/b", "", &"x".repeat(200)] {
        assert!(!is_plain_id(bad), "{bad}");
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[macros::async_test]
async fn file_store_round_trips_records_and_never_repeats_an_index() {
    let dir = std::env::temp_dir().join(format!("kaleidoswap-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = FileStore::new(&dir);
    assert!(store.list().await.unwrap().is_empty());
    assert_eq!(store.next_index().await.unwrap(), 0);
    assert_eq!(store.next_index().await.unwrap(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.join("index")).unwrap().trim(),
        "2"
    );

    let h = harness_with(Arc::new(MemoryStore::new()), FakeFlows::default());
    let q = reverse_quote(&h).await;
    let swap = h
        .kaleido
        .start(
            &q,
            StartOptions {
                destination: Some("tex1q50rtrmj2f8vl9tem8qpfw36ylw5jg9j24kmnvl".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let record = swap.record();
    assert!(store.create(&record).await.unwrap());
    let mut replacement = record.clone();
    replacement.raw_status = "replacement".into();
    assert!(!store.create(&replacement).await.unwrap());
    let back = store.get("rev-1").await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&back).unwrap(),
        serde_json::to_value(&record).unwrap()
    );
    store.put(&replacement).await.unwrap();
    let updated = store.get("rev-1").await.unwrap().unwrap();
    assert_eq!(updated.raw_status, "replacement");
    store.put(&record).await.unwrap();
    assert_eq!(store.list().await.unwrap().len(), 1);
    assert!(store.get("missing").await.unwrap().is_none());
    for bad in ["../escape", "a/b", ".hidden"] {
        assert_eq!(
            store.get(bad).await.unwrap_err().code,
            SwapErrorCode::StoreFailed
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("rev-1.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // Concurrent writes of one record never share a temporary file, so the
    // record on disk is always a whole one.
    let store = Arc::new(store);
    let writers: Vec<_> = (0..16)
        .map(|_| {
            let (store, record) = (store.clone(), record.clone());
            std::thread::spawn(move || {
                for _ in 0..20 {
                    store
                        .write(
                            "rev-1.json",
                            &serde_json::to_string_pretty(&record).unwrap(),
                        )
                        .unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    assert!(
        store.get("rev-1").await.unwrap().is_some(),
        "the record is still whole"
    );
    let leftovers = std::fs::read_dir(&dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        })
        .count();
    assert_eq!(leftovers, 0, "no temporary file is left behind");

    // A second instance on the same directory continues the counter.
    assert_eq!(FileStore::new(&dir).next_index().await.unwrap(), 2);

    // A counter that went back does not hand out an index again.
    std::fs::write(dir.join("index"), "0").unwrap();
    assert_eq!(store.next_index().await.unwrap(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[test]
fn file_store_instances_on_one_directory_never_share_an_index() {
    let dir = std::env::temp_dir().join(format!("kaleidoswap-store-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let takers: Vec<_> = (0..8)
        .map(|_| {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let store = FileStore::new(&dir);
                (0..10)
                    .map(|_| {
                        tokio::runtime::Builder::new_current_thread()
                            .build()
                            .unwrap()
                            .block_on(store.next_index())
                            .unwrap()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut all: Vec<u64> = takers.into_iter().flat_map(|t| t.join().unwrap()).collect();
    all.sort();
    let len = all.len();
    all.dedup();
    assert_eq!(all.len(), len, "an index was handed out twice");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[test]
fn file_store_instances_create_one_record() {
    let dir = std::env::temp_dir().join(format!(
        "kaleidoswap-store-create-shared-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let h = harness();
    let record = {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(started_reverse(&h)).record()
    };
    let creators: Vec<_> = (0..8)
        .map(|_| {
            let (dir, record) = (dir.clone(), record.clone());
            std::thread::spawn(move || {
                let store = FileStore::new(dir);
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(store.create(&record))
                    .unwrap()
            })
        })
        .collect();
    let created = creators
        .into_iter()
        .map(|creator| creator.join().unwrap())
        .filter(|created| *created)
        .count();
    assert_eq!(created, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[macros::async_test_all]
async fn start_skips_an_index_a_stored_record_already_uses() {
    let store = Arc::new(MemoryStore::new());
    let first = harness_with(store.clone(), FakeFlows::default());
    started_reverse(&first).await;
    // The same records under a store whose counter starts over.
    let rebuilt = Arc::new(MemoryStore::new());
    for record in store.list().await.unwrap() {
        rebuilt.put(&record).await.unwrap();
    }
    let h = harness_with(rebuilt, FakeFlows::default());
    *h.maker.reverse_id.lock().unwrap() = "rev-2".into();
    let swap = started_reverse(&h).await;
    assert_eq!(swap.record().state.swap_index, 1);
}

#[macros::async_test_all]
async fn mnemonic_signer_derives_what_the_master_key_derives() {
    let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    let master = SwapMasterKey::from_mnemonic(mnemonic, None, Network::Signet).unwrap();
    let signer = MnemonicSigner::from_swap_mnemonic(mnemonic, None, Network::Signet).unwrap();
    let keys = master.derive_swapkey(7).unwrap();
    assert_eq!(signer.public_key(7).await.unwrap(), keys.public_key());
    let signature = signer.sign_schnorr(7, [1; 32]).await.unwrap();
    Secp256k1::new()
        .verify_schnorr(
            &signature,
            &bitcoin::secp256k1::Message::from_digest([1; 32]),
            &keys.x_only_public_key().0,
        )
        .unwrap();
    assert_eq!(
        signer.derive_preimage(7).await.unwrap().sha256,
        Preimage::from_swap_key(&master.derive_swapkey(7).unwrap()).sha256
    );
}
