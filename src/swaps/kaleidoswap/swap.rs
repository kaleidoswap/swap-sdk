//! One swap in flight: the phase machine that claims and refunds.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::lock::Mutex as AsyncMutex;

use crate::error::Error;
use crate::network::{Chain as ChainKind, Network};
use crate::swaps::boltz::recovery_identity;
use crate::swaps::fees::{BTC_TX_SIZES, LIQUID_TX_SIZES};
use crate::util::{sleep, unix_now};

use super::errors::{SwapError, SwapErrorCode};
use super::flows::{ClaimAttempt, DefaultFlows, MakerApi, SwapFlows};
use super::options::{FeeRules, ReverseTimeoutHeadroom};
use super::quote::Protocol;
use super::record::{
    CreateResponse, LockupOutputs, SignedTx, SwapAction, SwapPhase, SwapRecord, SwapState,
};
use super::signer::{swap_preimage, IndexedSigner, SwapSigner};
use super::store::SwapStore;

pub(crate) struct Env {
    pub(super) network: Network,
    pub(super) maker_url: String,
    pub(super) maker: Arc<dyn MakerApi>,
    pub(super) store: Arc<dyn SwapStore>,
    pub(super) signer: Arc<dyn SwapSigner>,
    pub(super) flows: Arc<dyn SwapFlows>,
    pub(super) poll_interval: Duration,
    pub(super) quote_ttl: Duration,
    pub(super) reverse_timeout_headroom: ReverseTimeoutHeadroom,
    pub(super) fee_rules: FeeRules,
    /// One lock per swap id, shared by every handle this instance gives out
    /// on that id. Held only by live handles: an entry whose handles are all
    /// gone is dropped the next time a lock is handed out.
    pub(super) swap_locks: std::sync::Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl Env {
    /// The lock every handle on swap `id` shares, so a tick or a refund on
    /// one waits for any other in flight on the same swap.
    fn swap_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.swap_locks.lock().unwrap();
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(id.to_string(), Arc::downgrade(&lock));
        lock
    }

    /// Confines stored records to the maker origin and network this instance
    /// can safely query and settle on.
    pub(super) fn validate_record(
        &self,
        record: &SwapRecord,
        expected_id: Option<&str>,
    ) -> Result<(), SwapError> {
        if let Some(expected_id) = expected_id {
            if expected_id != record.id {
                return Err(SwapError::for_swap(
                    SwapErrorCode::StoreFailed,
                    "the store returned a record under a different id",
                    expected_id,
                ));
            }
        }
        let same_maker = match (
            recovery_identity(&record.maker_url),
            recovery_identity(&self.maker_url),
        ) {
            (Some(stored), Some(configured)) => stored == configured,
            _ => false,
        };
        if record.network != self.network || !same_maker {
            return Err(SwapError::for_swap(
                SwapErrorCode::StoreFailed,
                "the stored swap belongs to a different maker origin or network",
                &record.id,
            ));
        }
        Ok(())
    }
}

/// The fee cap a claim already under way is held to, in percent of the
/// lockup, unless [`FeePolicy::max_fee_percent`] is higher.
const UNDER_WAY_CLAIM_MAX_FEE_PERCENT: f64 = 50.0;

/// How far the current rate must be above the one an unconfirmed claim was
/// signed at before it is replaced.
const CLAIM_BUMP_TRIGGER: f64 = 1.1;

/// The lowest rate a claim signed at `rate` is replaced at. A replacement
/// must pay more in all, plus 1 sat/vB for its own size, and a cooperative
/// one is up to a quarter smaller than the script-path claim it replaces.
pub(super) fn replacement_rate(rate: f64) -> f64 {
    rate * 1.3 + 1.0
}

/// The virtual size a claim or refund is priced at for the fee cap, checked
/// before it is built: the larger of the sizes a spend of the lockup can
/// have, so a spend that takes the script path is covered.
pub(super) fn spend_vsize(liquid: bool) -> u64 {
    let sizes = if liquid {
        LIQUID_TX_SIZES
    } else {
        BTC_TX_SIZES
    };
    sizes.reverse_claim.max(sizes.normal_claim)
}

/// What a swap's lockup holds: the amount a claim or refund spends.
fn lockup_amount(record: &SwapRecord) -> u64 {
    match &record.state.response {
        CreateResponse::BoltzReverse(r) => r.onchain_amount,
        CreateResponse::BoltzSubmarine(r) => r.expected_amount,
    }
}

/// A swap id names a store entry — a file, for a file store — so a maker
/// cannot be allowed to pick anything but a plain token.
pub fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(super) struct Transition {
    pub(super) phase: SwapPhase,
    funded_seen: bool,
}

/// Boltz statuses onto the shared machine. A submarine that expires or whose
/// invoice fails after we funded it is refundable; before funding there is
/// nothing to refund. A reverse swap never needs a refund from us — the
/// maker's hold invoice expires on its own — so every failure there is `Failed`.
pub(super) fn map_status(protocol: Protocol, status: &str, state: &SwapState) -> Transition {
    let refundable = if protocol == Protocol::BoltzSubmarine && state.funded_seen {
        SwapPhase::Refundable
    } else {
        SwapPhase::Failed
    };
    let t = |phase, funded_seen| Transition { phase, funded_seen };
    match status {
        "swap.created" | "invoice.set" | "minerfee.paid" => t(SwapPhase::AwaitingFunding, false),
        "transaction.mempool" | "transaction.zeroconf.rejected" => t(SwapPhase::Funded, true),
        "transaction.confirmed" | "invoice.pending" => t(SwapPhase::Locked, true),
        "transaction.claim.pending" => t(SwapPhase::Claiming, true),
        "invoice.paid" | "invoice.settled" | "transaction.claimed" => t(SwapPhase::Settled, false),
        "transaction.refunded" => t(SwapPhase::Refunded, false),
        // The maker reclaimed its own lockup. A reverse swap has nothing left
        // to claim. `.mempool` is not emitted and is accepted the same way.
        // A submarine refund of the taker's lockup is `transaction.refunded`.
        "transaction.refunded.confirmed" | "transaction.refunded.mempool" => {
            if protocol == Protocol::BoltzReverse {
                t(SwapPhase::Failed, false)
            } else {
                t(
                    if state.funded_seen {
                        SwapPhase::Funded
                    } else {
                        SwapPhase::AwaitingFunding
                    },
                    false,
                )
            }
        }
        // Only a submarine swap has a lockup of ours to take back; a reverse
        // swap that fails is over, whatever the maker calls it.
        "transaction.lockupFailed" | "invoice.failedToPay" => {
            if protocol == Protocol::BoltzSubmarine {
                t(SwapPhase::Refundable, true)
            } else {
                t(SwapPhase::Failed, false)
            }
        }
        "swap.expired" | "invoice.expired" | "transaction.failed" | "invoice.error" => {
            t(refundable, false)
        }
        _ => t(
            if state.funded_seen {
                SwapPhase::Funded
            } else {
                SwapPhase::AwaitingFunding
            },
            false,
        ),
    }
}

/// Whether every output but a Liquid fee, whose script is empty, pays
/// `script`, as in the claims and refunds this layer builds.
pub(super) fn pays_only(output_scripts: &[String], script: &str) -> bool {
    let mut paid = output_scripts.iter().filter(|out| !out.is_empty());
    paid.clone().next().is_some() && paid.all(|out| out.eq_ignore_ascii_case(script))
}

/// Whether a reverse swap's claim has been started, saved or broadcast.
fn claim_under_way(state: &SwapState) -> bool {
    state.claim_started || state.pending_claim.is_some() || state.claim_txid.is_some()
}

/// Whether a failed refund attempt is one that waiting can fix: the timelock
/// has not matured yet, or the chain or the maker could not be reached. A
/// malformed address, a signing error or a spend the chain refused will fail
/// the same way every time, so retrying it only hides it. A 4xx answer to a
/// broadcast is a refusal, except one that names a timelock not yet final.
pub(super) fn spend_error_is_transient(error: &Error) -> bool {
    match error {
        // A locked device or a signer that timed out may answer next time.
        Error::Locktime(_) | Error::IO(_) | Error::HTTP(_) | Error::Signer(_) => true,
        Error::HTTPStatusNotSuccess(status, _) => !status.is_client_error(),
        #[cfg(feature = "esplora")]
        Error::Esplora(message) => {
            !message.starts_with("Broadcast rejected (4") || message.contains("non-final")
        }
        _ => false,
    }
}

/// Whether a refund spending a lockup that times out at `timeout` can enter
/// the block after `tip`: its locktime must be below that block's height.
pub(super) fn refund_timelock_matured(tip: u64, timeout: u64) -> bool {
    tip >= timeout
}

/// Whether a broadcast was refused because an input is missing or already
/// spent: the one answer that says the saved transaction can never confirm
/// as it stands.
pub(super) fn inputs_missing_or_spent(error: &Error) -> bool {
    let message = error.message().to_lowercase();
    [
        "missingorspent",
        "missing-inputs",
        "missing inputs",
        "txn-mempool-conflict",
    ]
    .iter()
    .any(|answer| message.contains(answer))
}

/// The two spends this layer signs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Spend {
    Claim,
    Refund,
}

impl Spend {
    fn name(self) -> &'static str {
        match self {
            Spend::Claim => "claim",
            Spend::Refund => "refund",
        }
    }

    pub(super) fn pending(self, record: &mut SwapRecord) -> &mut Option<SignedTx> {
        match self {
            Spend::Claim => &mut record.state.pending_claim,
            Spend::Refund => &mut record.state.pending_refund,
        }
    }
}

/// A handle over one record. Drive it with [`Swap::tick`] for one observation,
/// [`Swap::watch`] to follow it to the end, or [`Swap::settled`] to wait.
///
/// Every handle one [`KaleidoSwap`](super::client::KaleidoSwap) gives out on the same id — from `start`,
/// `swap` or `resume` — shares one lock: a tick or refund waits for any other
/// in flight on that swap, then reloads the record from the store before it
/// acts, so it sees a claim or refund another handle already recorded.
/// Separate instances over one store do not share it.
pub struct Swap {
    env: Arc<Env>,
    lock: Arc<AsyncMutex<()>>,
    current: std::sync::Mutex<SwapRecord>,
    /// Phase changes since the last drain, so a watcher sees every step a
    /// single `tick` took, not only where it ended.
    transitions: std::sync::Mutex<Vec<SwapPhase>>,
    /// Whether the last tick or refund failed in a way another attempt can
    /// get past (an immature timelock, a chain or maker outage, a claim
    /// broadcast with time left before the timeout), as opposed to one that
    /// will fail the same way again. Cleared as each attempt starts.
    retryable: std::sync::atomic::AtomicBool,
}

impl fmt::Debug for Swap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = self.current.lock().unwrap();
        f.debug_struct("Swap")
            .field("id", &r.id)
            .field("protocol", &r.protocol)
            .field("phase", &r.phase)
            .finish_non_exhaustive()
    }
}

impl Swap {
    pub(super) fn new(env: Arc<Env>, record: SwapRecord) -> Self {
        Self {
            lock: env.swap_lock(&record.id),
            env,
            current: std::sync::Mutex::new(record),
            transitions: std::sync::Mutex::new(vec![]),
            retryable: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The phase changes recorded since the previous call.
    pub fn drain_transitions(&self) -> Vec<SwapPhase> {
        std::mem::take(&mut *self.transitions.lock().unwrap())
    }

    pub fn id(&self) -> String {
        self.current.lock().unwrap().id.clone()
    }

    pub fn protocol(&self) -> Protocol {
        self.current.lock().unwrap().protocol
    }

    pub fn phase(&self) -> SwapPhase {
        self.current.lock().unwrap().phase
    }

    pub fn action(&self) -> SwapAction {
        self.current.lock().unwrap().action()
    }

    /// The record as this handle last saw it.
    pub fn record(&self) -> SwapRecord {
        self.current.lock().unwrap().clone()
    }

    pub(super) async fn persist(
        &self,
        update: impl FnOnce(&mut SwapRecord),
    ) -> Result<SwapRecord, SwapError> {
        let mut next = self.record();
        update(&mut next);
        // A swap that has ended leaves nothing saved to broadcast.
        if matches!(next.phase, SwapPhase::Settled | SwapPhase::Refunded) {
            next.state.pending_claim = None;
            next.state.pending_refund = None;
        }
        next.updated_at = unix_now();
        self.env.store.put(&next).await.map_err(|e| SwapError {
            code: SwapErrorCode::StoreFailed,
            message: format!("could not persist swap {}: {}", next.id, e.message),
            swap_id: Some(next.id.clone()),
        })?;
        let mut current = self.current.lock().unwrap();
        if next.phase != current.phase {
            self.transitions.lock().unwrap().push(next.phase);
        }
        *current = next.clone();
        Ok(next)
    }

    /// Takes up what another handle on this swap persisted since this one
    /// last looked. Called with the swap's lock held; the store is the
    /// record of truth, since every change lands there first.
    pub(super) async fn reload(&self) -> Result<(), SwapError> {
        let id = self.id();
        let Some(stored) = self.env.store.get(&id).await? else {
            return Ok(());
        };
        self.env.validate_record(&stored, Some(&id))?;
        let mut current = self.current.lock().unwrap();
        if stored.phase != current.phase {
            self.transitions.lock().unwrap().push(stored.phase);
        }
        *current = stored;
        Ok(())
    }

    async fn signer(&self) -> Result<IndexedSigner<'_>, SwapError> {
        IndexedSigner::new(self.env.signer.as_ref(), self.record().state.swap_index).await
    }

    /// One observation of the maker plus whatever action it calls for.
    /// Returns once that action's broadcast is recorded; the maker's own
    /// progress past it shows up on the next tick.
    pub async fn tick(&self) -> Result<SwapRecord, SwapError> {
        let _held = self.lock.lock().await;
        self.set_retryable(false);
        self.reload().await?;
        self.tick_locked().await
    }

    fn set_retryable(&self, retryable: bool) {
        self.retryable
            .store(retryable, std::sync::atomic::Ordering::Relaxed);
    }

    async fn tick_locked(&self) -> Result<SwapRecord, SwapError> {
        let before = self.record().phase;
        let result = self.tick_on_status().await;
        // Past its timeout a reverse swap whose preimage never left is over,
        // whatever the maker says: the Lightning payment goes back. Asked
        // last, and only when nothing moved, so that a slow chain server does
        // not hold back what the maker reports.
        let after = self.record();
        if after.phase == before
            && !before.is_terminal()
            && self.unclaimed_past_timeout(&after).await.unwrap_or(false)
        {
            return self.persist(|r| r.phase = SwapPhase::Failed).await;
        }
        result
    }

    async fn tick_on_status(&self) -> Result<SwapRecord, SwapError> {
        let mut before = self.record();
        if before.phase.is_terminal() {
            return Ok(before);
        }
        let reverse = before.protocol == Protocol::BoltzReverse;
        let status = match self.env.maker.swap_status(&before.id).await {
            Ok(status) => status,
            // A claim under way does not wait on the maker.
            Err(_) if reverse && claim_under_way(&before.state) => {
                return self.follow_claim(None).await
            }
            Err(e) if !reverse => {
                return self
                    .follow_without_maker(SwapError::from_core(e, Some(&before.id)))
                    .await
            }
            Err(e) => return Err(SwapError::from_core(e, Some(&before.id))),
        };
        let Transition {
            mut phase,
            mut funded_seen,
        } = map_status(before.protocol, &status, &before.state);

        // Once a claim is under way, or the maker reports the payment taken,
        // the chain decides how a reverse swap ends: it is settled when our
        // claim confirms, failed when something else spends the lockup.
        if reverse
            && (claim_under_way(&before.state)
                || matches!(phase, SwapPhase::Claiming | SwapPhase::Settled))
        {
            return self.follow_claim(Some(&status)).await;
        }
        let chain_err = |e: Error| self.chain_error(e);

        // A refund we broadcast ends the swap once it confirms, whatever the
        // maker reports: its status never says so for a submarine swap.
        if let Some(txid) = before.state.refund_txid.clone() {
            match self.recorded_refund_confirmed(&txid).await? {
                Some(true) => return self.refund_confirmed(&txid, Some(&status)).await,
                Some(false) => {}
                None => {
                    before = self.record();
                    Transition { phase, funded_seen } =
                        map_status(before.protocol, &status, &before.state);
                }
            }
        }

        // The maker's word does not end a submarine swap whose lockup nothing
        // has spent: the funds are still ours to take back. It waits as
        // `Claiming` for the maker's claim, and is refunded once the timelock
        // matures without one.
        if before.protocol == Protocol::BoltzSubmarine && phase == SwapPhase::Settled {
            let spender = self
                .env
                .flows
                .lockup_spender(&before)
                .await
                .map_err(chain_err)?;
            match spender {
                // The maker claimed.
                Some(spender) if !spender.pays_swap => {}
                // Our refund is out, though its broadcast was never recorded.
                Some(spender) if before.state.refund_txid.is_none() => {
                    return self.follow_own_refund(&spender.txid, Some(&status)).await;
                }
                _ if before.state.refund_txid.is_some() => phase = SwapPhase::Refundable,
                _ => {
                    if self
                        .env
                        .flows
                        .lockup_unspent(&before)
                        .await
                        .map_err(chain_err)?
                    {
                        funded_seen = true;
                        phase = if self
                            .refund_timelock_open(&before)
                            .await
                            .map_err(chain_err)?
                        {
                            SwapPhase::Refundable
                        } else {
                            SwapPhase::Claiming
                        };
                    }
                }
            }
        }

        // Nor does a refund the maker reports: funds still at the lockup are
        // refunded, and a refund of ours is followed until it confirms.
        if before.protocol == Protocol::BoltzSubmarine && phase == SwapPhase::Refunded {
            match self
                .env
                .flows
                .lockup_spender(&before)
                .await
                .map_err(chain_err)?
            {
                Some(spender) if spender.pays_swap => {
                    return self.follow_own_refund(&spender.txid, Some(&status)).await;
                }
                Some(_) => phase = SwapPhase::Settled,
                None if before.state.refund_txid.is_some() => phase = SwapPhase::Refundable,
                None if self
                    .env
                    .flows
                    .lockup_unspent(&before)
                    .await
                    .map_err(chain_err)? =>
                {
                    phase = SwapPhase::Refundable;
                    funded_seen = true;
                }
                // Funded, by what an earlier poll saw: the chain client has
                // not caught up.
                None if before.state.funded_seen => phase = before.phase,
                None => phase = SwapPhase::Failed,
            }
        }

        // An expired or failed submarine swap has something to refund when
        // its lockup holds funds, whether or not a poll saw them arrive. The
        // chain decides; an unreadable chain decides nothing yet.
        if before.protocol == Protocol::BoltzSubmarine
            && phase == SwapPhase::Failed
            && before.state.refund_txid.is_none()
            && self
                .env
                .flows
                .lockup_unspent(&before)
                .await
                .map_err(chain_err)?
        {
            phase = SwapPhase::Refundable;
            funded_seen = true;
        }

        // Past its timelock an untouched lockup is taken back whatever the
        // maker still reports. A chain that cannot be read is asked again on
        // the next tick.
        if !phase.is_terminal() && self.refund_due(&before).await.unwrap_or(false) {
            phase = SwapPhase::Refundable;
            funded_seen = true;
        }

        // A claim or refund saved before a broadcast whose outcome was never
        // recorded — the process stopped in between — is finished before
        // anything else is decided: the chain may already have it, and a
        // second one signed now would spend the same lockup.
        if !matches!(phase, SwapPhase::Settled | SwapPhase::Refunded) {
            if let Some(tx) = before.state.pending_refund.clone() {
                return self.broadcast_saved(Spend::Refund, tx, Some(&status)).await;
            }
            if let Some(tx) = before.state.pending_claim.clone() {
                return self.broadcast_saved_claim(tx, Some(&status)).await;
            }
        }

        // A refund we already broadcast is not undone by the maker still
        // reporting the phase that triggered it.
        if before.state.refund_txid.is_some() && !phase.is_terminal() {
            return self
                .persist(|r| {
                    r.raw_status = status.clone();
                    r.phase = SwapPhase::Refunding;
                })
                .await;
        }

        self.persist(|r| {
            r.raw_status = status.clone();
            r.phase = phase;
            if funded_seen {
                r.state.funded_seen = true;
            }
        })
        .await?;

        match (phase, before.protocol) {
            (SwapPhase::Locked, Protocol::BoltzReverse) => self.claim_now().await,
            (SwapPhase::Refundable, _) => self.refund_now().await,
            _ => Ok(self.record()),
        }
    }

    /// Whether the lockup holds funds that no transaction spends, in a block
    /// or in the mempool.
    async fn lockup_left(&self, record: &SwapRecord) -> Result<bool, Error> {
        Ok(self.env.flows.lockup_outputs(record).await?.left)
    }

    /// Takes a refund of ours that is on the chain, recorded or not, one step.
    async fn follow_own_refund(
        &self,
        txid: &str,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        let confirmed = self.env.flows.tx_confirmed(&record, txid).await;
        if confirmed.map_err(|e| self.chain_error(e))? {
            return self.refund_confirmed(txid, status).await;
        }
        self.record_sent(Spend::Refund, txid, status).await
    }

    /// A refund confirmed. What it left at the lockup address, another
    /// deposit, is refunded next; with nothing left the swap ends: `Settled`
    /// if the maker took a deposit too, `Refunded` otherwise. A remainder
    /// that cannot be refunded, as one below its own fee, does not keep the
    /// swap open.
    async fn refund_confirmed(
        &self,
        txid: &str,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        if let Some(tx) = record.state.pending_refund.clone() {
            if tx.txid != txid {
                return self.broadcast_saved(Spend::Refund, tx, status).await;
            }
        }
        let outputs = self.env.flows.lockup_outputs(&record).await;
        let outputs = outputs.map_err(|e| self.chain_error(e))?;
        if outputs.left {
            self.persist(|r| {
                if let Some(status) = status {
                    r.raw_status = status.to_string();
                }
            })
            .await?;
            match self.start_refund().await {
                Err(e) if self.refund_impossible(&e) => {
                    log::warn!("Swap {}: remainder not refunded: {}", record.id, e.message);
                }
                result => return result,
            }
        }
        self.persist(|r| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
            r.state.refund_txid = Some(txid.to_string());
            r.phase = if outputs.taken {
                SwapPhase::Settled
            } else {
                SwapPhase::Refunded
            };
        })
        .await
    }

    /// Whether a refund failed for good before anything was signed.
    fn refund_impossible(&self, error: &SwapError) -> bool {
        !self.keeps_watching(error) && self.record().state.pending_refund.is_none()
    }

    fn chain_error(&self, e: Error) -> SwapError {
        SwapError::for_swap(
            SwapErrorCode::ChainUnreachable,
            format!("could not read the chain: {e:?}"),
            &self.id(),
        )
    }

    /// Whether a submarine swap's lockup holds something to be taken back
    /// without the maker: its timelock has matured and nothing spends it.
    async fn refund_due(&self, record: &SwapRecord) -> Result<bool, Error> {
        Ok(record.protocol == Protocol::BoltzSubmarine
            && record.state.refund_txid.is_none()
            && self.refund_timelock_open(record).await?
            && self.lockup_left(record).await?)
    }

    /// Takes a submarine swap one step on what the chain shows while the
    /// maker does not answer: a confirmed spend of the lockup ends the swap,
    /// a saved refund is broadcast, and a lockup past its timelock is
    /// refunded. Anything else waits for the maker, whose `error` is
    /// returned.
    async fn follow_without_maker(&self, error: SwapError) -> Result<SwapRecord, SwapError> {
        let mut record = self.record();
        let chain_err = |e: Error| self.chain_error(e);
        let flows = &self.env.flows;
        if let Some(txid) = record.state.refund_txid.clone() {
            if self.recorded_refund_confirmed(&txid).await?.is_none() {
                record = self.record();
            }
        }
        // A refund of ours comes first; the maker's claim ends the swap even
        // with another deposit left, which `refund` takes back.
        let spender = flows.lockup_spender(&record).await.map_err(chain_err)?;
        if let Some(spender) = &spender {
            let confirmed = flows
                .tx_confirmed(&record, &spender.txid)
                .await
                .map_err(chain_err)?;
            if confirmed && !spender.pays_swap {
                return self.persist(|r| r.phase = SwapPhase::Settled).await;
            }
            if confirmed {
                return self.refund_confirmed(&spender.txid, None).await;
            }
            if spender.pays_swap && record.state.refund_txid.is_none() {
                return self.record_sent(Spend::Refund, &spender.txid, None).await;
            }
            return Err(error);
        }
        if let Some(tx) = record.state.pending_refund.clone() {
            return self.broadcast_saved(Spend::Refund, tx, None).await;
        }
        if !self.refund_due(&record).await.map_err(chain_err)? {
            return Err(error);
        }
        self.start_refund().await
    }

    async fn start_refund(&self) -> Result<SwapRecord, SwapError> {
        self.persist(|r| {
            r.phase = SwapPhase::Refundable;
            r.state.funded_seen = true;
        })
        .await?;
        self.refund_now().await
    }

    /// Whether a submarine swap's script-path refund can confirm.
    async fn refund_timelock_open(&self, record: &SwapRecord) -> Result<bool, Error> {
        let CreateResponse::BoltzSubmarine(r) = &record.state.response else {
            return Ok(false);
        };
        let tip = u64::from(self.env.flows.lockup_tip_height(record).await?);
        Ok(refund_timelock_matured(tip, r.timeout_block_height))
    }

    async fn unclaimed_past_timeout(&self, record: &SwapRecord) -> Result<bool, Error> {
        let CreateResponse::BoltzReverse(r) = &record.state.response else {
            return Ok(false);
        };
        if claim_under_way(&record.state)
            || self.env.flows.lockup_tip_height(record).await? < r.timeout_block_height
        {
            return Ok(false);
        }
        // An older copy of the record may not know of a claim that went out.
        let spender = self.env.flows.lockup_spender(record).await?;
        Ok(!spender.is_some_and(|s| s.pays_swap))
    }

    async fn claim_now(&self) -> Result<SwapRecord, SwapError> {
        // A first claim past the timeout would only reveal the preimage.
        let past = self.unclaimed_past_timeout(&self.record()).await;
        if past.unwrap_or(false) {
            return self.persist(|r| r.phase = SwapPhase::Failed).await;
        }
        let rate = self.spend_fee_rate(Spend::Claim, &self.record()).await?;
        self.claim_at(rate).await
    }

    /// Signs, saves and broadcasts a claim at `rate`.
    async fn claim_at(&self, rate: f64) -> Result<SwapRecord, SwapError> {
        let signer = self.signer().await?;
        let record = self.record();
        let preimage = swap_preimage(
            self.env.signer.as_ref(),
            signer.index,
            record.state.preimage_salt.as_deref(),
        )
        .await?;
        let attempt = ClaimAttempt {
            fee_sat_per_vb: rate,
            preimage_out: record.state.claim_started.into(),
            swap: Some(self),
        };
        let tx = match self
            .env
            .flows
            .sign_claim(&record, &signer, &preimage, &attempt)
            .await
        {
            Ok(tx) => tx,
            Err(e) => {
                let retryable = attempt.preimage_out()
                    || spend_error_is_transient(&e)
                    || self.claim_has_time(&record).await.unwrap_or(true);
                self.set_retryable(retryable);
                return Err(SwapError::from_core(e, Some(&record.id)));
            }
        };
        let saved = self
            .persist(|r| {
                r.state.pending_claim = Some(tx.clone());
                r.state.claim_fee_rate = Some(rate);
            })
            .await;
        // With the preimage out, a store that fails does not hold the claim
        // back: the chain shows it to the next tick.
        if !attempt.preimage_out() {
            saved?;
        }
        self.broadcast_saved(Spend::Claim, tx, None).await
    }

    /// The rate to replace an unconfirmed claim at, when the current one has
    /// risen clear of the rate it was signed at and the fee cap leaves room.
    /// Bitcoin only: a cooperative Liquid claim does not signal
    /// replaceability.
    async fn claim_bump_rate(&self) -> Option<f64> {
        let record = self.record();
        let signed = record.state.claim_fee_rate?;
        if matches!(DefaultFlows::chain_kind(&record), ChainKind::Liquid(_)) {
            return None;
        }
        let rate = self.spend_fee_rate(Spend::Claim, &record).await.ok()?;
        let bumped = rate.max(replacement_rate(signed));
        (rate > signed * CLAIM_BUMP_TRIGGER && bumped <= self.under_way_rate_cap(&record))
            .then_some(bumped)
    }

    /// The highest rate a claim already under way is signed at.
    fn under_way_rate_cap(&self, record: &SwapRecord) -> f64 {
        let rules = &self.env.fee_rules;
        let liquid = matches!(DefaultFlows::chain_kind(record), ChainKind::Liquid(_));
        let percent = rules.max_fee_percent.max(UNDER_WAY_CLAIM_MAX_FEE_PERCENT);
        lockup_amount(record) as f64 * percent / 100.0 / spend_vsize(liquid) as f64
    }

    /// Broadcasts a saved claim, or, when the chain does not take it and the
    /// current rate is well above its own, one signed anew.
    async fn broadcast_saved_claim(
        &self,
        tx: SignedTx,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let result = self.broadcast_saved(Spend::Claim, tx, status).await;
        let refused = result
            .as_ref()
            .is_err_and(|e| e.code != SwapErrorCode::StoreFailed);
        let state = self.record().state;
        if refused && state.claim_started && state.pending_claim.is_some() {
            if let Some(rate) = self.claim_bump_rate().await {
                return self.claim_at(rate).await;
            }
        }
        result
    }

    /// Whether a recorded claim or refund is in a block, or `None` when the
    /// chain no longer has it: replaced or dropped from the mempool.
    async fn spend_confirmed(
        &self,
        record: &SwapRecord,
        txid: &str,
    ) -> Result<Option<bool>, Error> {
        let error = match self.env.flows.tx_confirmed(record, txid).await {
            Ok(confirmed) => return Ok(Some(confirmed)),
            Err(error) => error,
        };
        let tx = SignedTx {
            txid: txid.to_string(),
            hex: String::new(),
        };
        if self.env.flows.tx_seen(record, &tx).await? {
            return Err(error);
        }
        Ok(None)
    }

    /// [`Self::spend_confirmed`] for the recorded refund, which is forgotten
    /// when the chain no longer has it: the lockup is refunded again.
    async fn recorded_refund_confirmed(&self, txid: &str) -> Result<Option<bool>, SwapError> {
        let confirmed = self.spend_confirmed(&self.record(), txid).await;
        let confirmed = confirmed.map_err(|e| self.chain_error(e))?;
        if confirmed.is_none() {
            self.persist(|r| {
                r.state.refund_txid = None;
                if r.phase == SwapPhase::Refunding {
                    r.phase = SwapPhase::Refundable;
                }
            })
            .await?;
        }
        Ok(confirmed)
    }

    /// Takes a reverse swap's claim one step on what the chain shows: a
    /// saved claim is broadcast, a recorded one settles the swap once it
    /// confirms, and a lockup still unspent is claimed. A lockup spent by
    /// anything that does not pay this swap fails it.
    async fn follow_claim(&self, status: Option<&str>) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        let chain_err = |e: Error| {
            SwapError::for_swap(
                SwapErrorCode::ChainUnreachable,
                format!("could not read the chain: {e:?}"),
                &record.id,
            )
        };
        let with_status = |r: &mut SwapRecord| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
        };
        if let Some(tx) = record.state.pending_claim.clone() {
            return self.broadcast_saved_claim(tx, status).await;
        }
        if let Some(txid) = record.state.claim_txid.clone() {
            if self
                .spend_confirmed(&record, &txid)
                .await
                .map_err(chain_err)?
                == Some(true)
            {
                return self
                    .persist(|r| {
                        with_status(r);
                        r.phase = SwapPhase::Settled;
                    })
                    .await;
            }
        }
        let flows = &self.env.flows;
        match flows.lockup_spender(&record).await.map_err(chain_err)? {
            Some(spender) if spender.pays_swap => {
                if record.state.claim_txid.as_deref() == Some(spender.txid.as_str()) {
                    let followed = self
                        .persist(|r| {
                            with_status(r);
                            r.phase = SwapPhase::Claiming;
                        })
                        .await?;
                    let Some(rate) = self.claim_bump_rate().await else {
                        return Ok(followed);
                    };
                    // The claim it would replace still stands.
                    self.claim_at(rate).await.or_else(|e| {
                        log::warn!("Swap {}: claim not replaced: {}", record.id, e.message);
                        Ok(self.record())
                    })
                } else {
                    self.record_sent(Spend::Claim, &spender.txid, status).await
                }
            }
            Some(spender) => {
                self.persist(|r| {
                    with_status(r);
                    r.phase = SwapPhase::Failed;
                })
                .await?;
                Err(SwapError::for_swap(
                    SwapErrorCode::SwapFailed,
                    format!(
                        "the lockup is spent by {}, which does not pay this swap",
                        spender.txid
                    ),
                    &record.id,
                ))
            }
            None => {
                // A claim the chain still has is waited on, even before
                // the lockup's history lists it.
                if let Some(txid) = &record.state.claim_txid {
                    let seen = SignedTx {
                        txid: txid.clone(),
                        hex: String::new(),
                    };
                    if flows.tx_seen(&record, &seen).await.map_err(chain_err)? {
                        return self
                            .persist(|r| {
                                with_status(r);
                                r.phase = SwapPhase::Claiming;
                            })
                            .await;
                    }
                }
                if flows.lockup_unspent(&record).await.map_err(chain_err)? {
                    let saved = self
                        .persist(|r| {
                            with_status(r);
                            r.state.claim_txid = None;
                        })
                        .await;
                    if !record.state.claim_started {
                        saved?;
                    }
                    return self.claim_now().await;
                }
                if claim_under_way(&record.state) {
                    // The lockup was there to claim; the chain client has
                    // not caught up with it, or with what spent it.
                    return self
                        .persist(|r| {
                            with_status(r);
                            r.phase = SwapPhase::Claiming;
                        })
                        .await;
                }
                // Nothing of ours was ever locked or claimed: the maker's
                // report stands until the timeout.
                let phase = if self.unclaimed_past_timeout(&record).await.unwrap_or(false) {
                    SwapPhase::Failed
                } else {
                    status
                        .map(|s| map_status(record.protocol, s, &record.state).phase)
                        .unwrap_or(record.phase)
                };
                self.persist(|r| {
                    with_status(r);
                    r.phase = phase;
                })
                .await
            }
        }
    }

    async fn refund_now(&self) -> Result<SwapRecord, SwapError> {
        let signer = self.signer().await?;
        let record = self.record();
        if record.state.refund_address.is_none() {
            return Err(SwapError::for_swap(
                SwapErrorCode::RefundAddressRequired,
                "no refund address was recorded for this swap",
                &record.id,
            ));
        }
        let rate = self.spend_fee_rate(Spend::Refund, &record).await?;
        let tx = match self.env.flows.sign_refund(&record, &signer, rate).await {
            Ok(tx) => tx,
            Err(e) => {
                self.set_retryable(spend_error_is_transient(&e));
                return Err(SwapError::from_core(e, Some(&record.id)));
            }
        };
        self.save_and_broadcast(Spend::Refund, tx).await
    }

    /// The rate a claim or refund of `record` is signed at: the fixed rate,
    /// raised to the chain's floor, or the chain's estimate under
    /// [`FeePolicy`]. Read before anything is built, so a claim refused here
    /// has handed the maker nothing.
    ///
    /// A claim already under way may have handed out the preimage, so it is
    /// never refused here. It is signed at the higher of the recorded rate
    /// (see [`SwapState::claim_fee_rate`]) and the current one (the recorded rate,
    /// or the ceiling when there is none, if no estimate can be read), held
    /// under [`UNDER_WAY_CLAIM_MAX_FEE_PERCENT`] of the lockup and never below
    /// the floor.
    pub(super) async fn spend_fee_rate(
        &self,
        kind: Spend,
        record: &SwapRecord,
    ) -> Result<f64, SwapError> {
        let rules = &self.env.fee_rules;
        let liquid = matches!(DefaultFlows::chain_kind(record), ChainKind::Liquid(_));
        let (floor, ceiling) = rules.bounds(liquid);
        let current = match rules.fixed {
            Some(rate) => Ok(rate.max(floor)),
            None => self
                .env
                .flows
                .fee_estimates(record)
                .await
                .map(|estimates| rules.rate_from(&estimates, liquid)),
        };
        let vsize = spend_vsize(liquid) as f64;
        let amount = lockup_amount(record) as f64;
        let sent = record.state.claim_started || record.state.claim_txid.is_some();
        if kind == Spend::Claim && sent {
            let recorded = record.state.claim_fee_rate;
            let rate = match (current, recorded) {
                (Ok(current), Some(recorded)) => current.max(recorded),
                (Ok(current), None) => current,
                (Err(_), Some(recorded)) => recorded,
                (Err(_), None) => ceiling,
            };
            return Ok(rate.min(self.under_way_rate_cap(record)).max(floor));
        }
        let rate = current.map_err(|e| {
            SwapError::for_swap(
                SwapErrorCode::ChainUnreachable,
                format!("could not read fee estimates: {e:?}"),
                &record.id,
            )
        })?;
        let fee = (vsize * rate).ceil();
        if fee > amount * rules.max_fee_percent / 100.0 {
            return Err(SwapError::for_swap(
                SwapErrorCode::FeeTooHigh,
                format!(
                    "a {} at {rate} sat/vB would pay about {fee} sat of the {amount} sat lockup, \
                     over the {}% the fee policy allows",
                    kind.name(),
                    rules.max_fee_percent
                ),
                &record.id,
            ));
        }
        Ok(rate)
    }

    /// Saves a signed claim or refund, then broadcasts it: a broadcast that
    /// reaches the chain is never one the record has no trace of.
    async fn save_and_broadcast(&self, kind: Spend, tx: SignedTx) -> Result<SwapRecord, SwapError> {
        self.persist(|r| *kind.pending(r) = Some(tx.clone()))
            .await?;
        self.broadcast_saved(kind, tx, None).await
    }

    /// Broadcasts a saved claim or refund and records its txid once the
    /// chain has it: accepted now, or already there from a broadcast whose
    /// answer was lost.
    ///
    /// The saved transaction is dropped only on a definite answer that its
    /// inputs are missing or spent, and only after a fresh look at what spends
    /// the lockup: a spend paying this swap is recorded as its claim or
    /// refund, whatever its txid; any other spend ends the attempt; no spend
    /// leaves the next attempt to sign afresh. Every other failure keeps the
    /// saved transaction for the next attempt.
    async fn broadcast_saved(
        &self,
        kind: Spend,
        tx: SignedTx,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        let record = self.record();
        let chain_err = |e: Error| {
            SwapError::for_swap(
                SwapErrorCode::ChainUnreachable,
                format!("could not read the chain: {e:?}"),
                &record.id,
            )
        };
        // Nobody has the preimage yet: too close to the timeout, it stays here.
        if kind == Spend::Claim && !record.state.claim_started {
            if !self.claim_has_time(&record).await.map_err(chain_err)? {
                self.persist(|r| {
                    if let Some(status) = status {
                        r.raw_status = status.to_string();
                    }
                    r.state.pending_claim = None;
                    r.state.claim_fee_rate = None;
                })
                .await?;
                return Err(SwapError::for_swap(
                    SwapErrorCode::SwapFailed,
                    "too close to the lockup's timeout to send its claim",
                    &record.id,
                ));
            }
            self.persist(|r| r.state.claim_started = true).await?;
        }
        let error = match self.env.flows.broadcast(&record, &tx).await {
            Ok(()) => return self.record_sent(kind, &tx.txid, status).await,
            Err(error) => error,
        };
        if self
            .env
            .flows
            .tx_seen(&record, &tx)
            .await
            .map_err(chain_err)?
        {
            return self.record_sent(kind, &tx.txid, status).await;
        }
        let with_status = |r: &mut SwapRecord| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
        };
        if inputs_missing_or_spent(&error) {
            let spender = self
                .env
                .flows
                .lockup_spender(&record)
                .await
                .map_err(chain_err)?;
            match spender {
                Some(spender) if spender.pays_swap => {
                    return self.record_sent(kind, &spender.txid, status).await;
                }
                Some(spender) => {
                    self.persist(|r| {
                        with_status(r);
                        *kind.pending(r) = None;
                    })
                    .await?;
                    // Another deposit may still be there to refund.
                    self.set_retryable(
                        kind == Spend::Refund && self.lockup_left(&record).await.unwrap_or(true),
                    );
                    return Err(SwapError::for_swap(
                        SwapErrorCode::SwapFailed,
                        format!(
                            "the lockup is spent by {}, which does not pay this swap",
                            spender.txid
                        ),
                        &record.id,
                    ));
                }
                None => {
                    self.persist(|r| {
                        with_status(r);
                        *kind.pending(r) = None;
                    })
                    .await?;
                    self.set_retryable(true);
                    return Err(SwapError::from_core(error, Some(&record.id)));
                }
            }
        }
        // A replacement the chain refused leaves the claim it was to replace.
        if kind == Spend::Claim
            && record.state.claim_txid.is_some()
            && !spend_error_is_transient(&error)
        {
            return self
                .persist(|r| {
                    with_status(r);
                    r.state.pending_claim = None;
                })
                .await;
        }
        // A claim that went out may have shown the preimage: it is tried
        // until something spends the lockup.
        let retryable = kind == Spend::Claim || spend_error_is_transient(&error);
        self.set_retryable(retryable);
        if status.is_some() {
            self.persist(with_status).await?;
        }
        Err(SwapError::from_core(error, Some(&record.id)))
    }

    /// Whether a reverse swap's lockup is still further from its timeout
    /// than the claim path's safety margin, by our own chain client.
    async fn claim_has_time(&self, record: &SwapRecord) -> Result<bool, Error> {
        use crate::swaps::ClaimPolicy;
        let CreateResponse::BoltzReverse(r) = &record.state.response else {
            return Ok(false);
        };
        let margin = match DefaultFlows::chain_kind(record) {
            ChainKind::Bitcoin(_) => ClaimPolicy::BITCOIN_SAFETY_MARGIN_BLOCKS,
            ChainKind::Liquid(_) => ClaimPolicy::LIQUID_SAFETY_MARGIN_BLOCKS,
        };
        let tip = self.env.flows.lockup_tip_height(record).await?;
        Ok(tip.saturating_add(margin) < r.timeout_block_height)
    }

    /// Records a claim or refund the chain has, and clears what was saved.
    async fn record_sent(
        &self,
        kind: Spend,
        txid: &str,
        status: Option<&str>,
    ) -> Result<SwapRecord, SwapError> {
        self.persist(|r| {
            if let Some(status) = status {
                r.raw_status = status.to_string();
            }
            *kind.pending(r) = None;
            match kind {
                Spend::Claim => {
                    r.phase = SwapPhase::Claiming;
                    r.state.claim_txid = Some(txid.to_string());
                }
                Spend::Refund => {
                    r.phase = SwapPhase::Refunding;
                    r.state.refund_txid = Some(txid.to_string());
                }
            }
        })
        .await
    }

    /// Unwinds a `Refundable` swap, or a submarine swap in any phase whose
    /// lockup is unspent past its timelock, with or without the maker. The
    /// driver does this on its own; it is here for a caller who wants to
    /// decide.
    ///
    /// The driver stops at a swap's end. On a submarine swap that ended,
    /// `Settled` too, this takes back any other deposit still at its lockup
    /// address; after a maker's claim that works once the timelock matures.
    /// Follow it with [`Swap::watch`] or [`Swap::tick`] as any refund.
    pub async fn refund(&self) -> Result<SwapRecord, SwapError> {
        let _held = self.lock.lock().await;
        self.set_retryable(false);
        self.reload().await?;
        let mut record = self.record();
        if let Some(txid) = record.state.refund_txid.clone() {
            if !record.phase.is_terminal() && record.phase != SwapPhase::Refundable {
                if self.recorded_refund_confirmed(&txid).await?.is_some() {
                    return Ok(record);
                }
                record = self.record();
            }
        }
        if record.phase.is_terminal() {
            // A swap that ended can still have funds at its lockup: another
            // deposit, one that arrived late, or a claim the maker reported
            // and never made.
            let outputs = if record.protocol == Protocol::BoltzSubmarine {
                let outputs = self.env.flows.lockup_outputs(&record).await;
                outputs.map_err(|e| self.chain_error(e))?
            } else {
                LockupOutputs {
                    left: false,
                    taken: false,
                }
            };
            if !outputs.left
                && (record.phase == SwapPhase::Refunded || record.state.refund_txid.is_some())
            {
                return Ok(record);
            }
            // Once it paid, the maker co-signs no refund.
            if outputs.left && outputs.taken {
                let open = self.refund_timelock_open(&record).await;
                if !open.map_err(|e| self.chain_error(e))? {
                    self.set_retryable(true);
                    return Err(SwapError::for_swap(
                        SwapErrorCode::SwapFailed,
                        "another deposit is left at the lockup; it can be refunded once the \
                         timelock matures",
                        &record.id,
                    ));
                }
            }
            if !outputs.left {
                return Err(SwapError::for_swap(
                    SwapErrorCode::SwapFailed,
                    format!(
                        "swap {} is {}, not refundable",
                        record.id,
                        record.phase.as_str()
                    ),
                    &record.id,
                ));
            }
            return match self.start_refund().await {
                // It ends as it had.
                Err(e) if self.refund_impossible(&e) => {
                    self.persist(|r| {
                        r.phase = record.phase;
                        r.state = record.state;
                    })
                    .await?;
                    Err(e)
                }
                result => result,
            };
        }
        if let Some(tx) = record.state.pending_refund.clone() {
            return self.broadcast_saved(Spend::Refund, tx, None).await;
        }
        if record.phase != SwapPhase::Refundable {
            let due = self.refund_due(&record).await.map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::ChainUnreachable,
                    format!("could not read the chain: {e:?}"),
                    &record.id,
                )
            })?;
            if due {
                return self.start_refund().await;
            }
            return Err(SwapError::for_swap(
                SwapErrorCode::SwapFailed,
                format!(
                    "swap {} is {}, not refundable",
                    record.id,
                    record.phase.as_str()
                ),
                &record.id,
            ));
        }
        self.refund_now().await
    }

    /// Follows the swap to a terminal phase, calling `on_phase` on every
    /// transition. Resolves with the record on `Settled`; any other end is
    /// an error. A maker, chain or store it cannot reach, a refund that
    /// cannot be spent yet (its timelock has not matured and the maker will
    /// not co-sign), or a claim broadcast that failed while the lockup is
    /// still clear of its timeout, is waited out rather than ending the watch.
    pub async fn watch<F>(&self, mut on_phase: F) -> Result<SwapRecord, SwapError>
    where
        F: FnMut(SwapPhase) + Send,
    {
        self.drain_transitions();
        loop {
            let ticked = self.tick().await;
            // A tick can move the phase and then fail, as a refund that
            // cannot be spent yet does: report the move either way.
            for phase in self.drain_transitions() {
                on_phase(phase);
            }
            let record = match ticked {
                Ok(record) => record,
                Err(error) if self.keeps_watching(&error) => {
                    sleep(self.env.poll_interval).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match record.phase {
                SwapPhase::Settled => return Ok(record),
                SwapPhase::Refunded => {
                    return Err(SwapError::for_swap(
                        SwapErrorCode::SwapFailed,
                        format!("swap {} was refunded", record.id),
                        &record.id,
                    ))
                }
                SwapPhase::Failed => {
                    let code = if record.raw_status.contains("expired") {
                        SwapErrorCode::SwapExpired
                    } else {
                        SwapErrorCode::SwapFailed
                    };
                    return Err(SwapError::for_swap(
                        code,
                        format!("swap {} failed: {}", record.id, record.raw_status),
                        &record.id,
                    ));
                }
                _ => sleep(self.env.poll_interval).await,
            }
        }
    }

    /// Whether `error` is one more poll can get past: a maker, chain or
    /// store that could not be reached, or a spend that failed in a way
    /// another attempt can get past.
    pub(super) fn keeps_watching(&self, error: &SwapError) -> bool {
        matches!(
            error.code,
            SwapErrorCode::MakerUnreachable
                | SwapErrorCode::ChainUnreachable
                | SwapErrorCode::StoreFailed
                | SwapErrorCode::FeeTooHigh
        ) || (error.code != SwapErrorCode::Aborted
            && self.retryable.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// [`Swap::watch`] without a listener.
    pub async fn settled(&self) -> Result<SwapRecord, SwapError> {
        self.watch(|_| {}).await
    }
}
