//! A seeded simulator of the high-level layer: one swap, the chain its
//! lockup lives on, the maker and the Lightning payment, all in memory, with
//! faults drawn from a seed. A failing run prints its seed and its trace;
//! `SIM_SEED` replays it, logging every tick.
//!
//! The chain model follows what [`DefaultFlows`] does over an Esplora: an
//! output spent only in the mempool still lists as unspent, a transaction
//! the server does not have is an error to `tx_confirmed`, and a claim goes
//! through the real [`ClaimPolicy`] before the preimage leaves.
//!
//! Not modelled: reorgs, Liquid, zero-conf, transaction encoding.

use super::*;
use crate::network::{BitcoinChain, OutputSpend, OutputStatus};
use crate::swaps::ClaimPolicy;
use std::sync::atomic::{AtomicBool, Ordering};

const START: u32 = 100;
const TIMEOUT: u32 = START + 40;
const REFUND_ADDRESS: &str = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

struct Rng(u64);

impl Rng {
    /// SplitMix64.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn percent(&mut self, p: u64) -> bool {
        self.below(100) < p
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Maker {
    /// Follows the protocol; its Lightning payment may fail.
    Honest,
    /// Honest until this height, then never answers again.
    GoneFrom(u32),
    /// Honest until this height, then repeats its last status and does
    /// nothing else.
    StuckFrom(u32),
    /// Reports statuses at random and never co-signs or pays.
    Erratic,
}

/// What a run throws at the swap. Percentages are per call unless noted.
#[derive(Debug, Clone)]
struct Plan {
    maker: Maker,
    payment_fails: bool,
    maker_errors: u64,
    chain_errors: u64,
    /// Broadcasts that land but whose answer is lost.
    lost_answers: u64,
    store_errors: u64,
    /// Per block: the app restarts on the same store.
    restarts: u64,
    /// Per block: the mempool drops the SDK's unconfirmed transactions.
    evictions: u64,
    /// Heights the chain client is down for.
    outage: std::ops::Range<u32>,
    /// Rate a transaction needs to be mined, by height; 1 sat/vB elsewhere.
    fees: Vec<(std::ops::Range<u32>, f64)>,
    /// The maker's cooperative claim endpoint is down: the preimage leaves
    /// only with the claim's own broadcast.
    claims_alone: bool,
    /// The swap must reach a terminal phase, not only leave no money behind.
    must_end: bool,
    /// An erratic maker also reports refunds.
    reports_refunds: bool,
    /// A refund spends one output at a time, as on Liquid.
    one_by_one: bool,
    /// Submarine deposits: height and offset from the amount asked for.
    deposits: Vec<(u32, i64)>,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            maker: Maker::Honest,
            payment_fails: false,
            maker_errors: 0,
            chain_errors: 0,
            lost_answers: 0,
            store_errors: 0,
            restarts: 0,
            evictions: 0,
            outage: 0..0,
            fees: vec![],
            claims_alone: false,
            must_end: true,
            reports_refunds: false,
            one_by_one: false,
            deposits: vec![(START + 1, 0)],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Claim,
    Refund,
    MakerClaim,
    MakerRefund,
}

impl Kind {
    fn ours(self) -> bool {
        matches!(self, Kind::Claim | Kind::Refund)
    }
}

#[derive(Debug, Clone)]
struct Tx {
    txid: String,
    kind: Kind,
    rate: f64,
    inputs: Vec<usize>,
    locktime: u32,
    mined: Option<u32>,
}

#[derive(Debug)]
struct Lockup {
    amount: u64,
    mined: Option<u32>,
}

/// The conditions at the moment the preimage first left the SDK.
#[derive(Debug)]
struct Reveal {
    tip: u32,
    rate: f64,
    lockup_mined: bool,
}

struct World {
    rng: Rng,
    plan: Plan,
    /// Faults are drawn only between `start` and the final calm stretch.
    faulty: bool,
    reverse: bool,
    height: u32,
    expected: u64,
    lockups: Vec<Lockup>,
    signed: Vec<Tx>,
    /// Mempool and blocks.
    txs: Vec<Tx>,
    status: String,
    payment_failed: bool,
    /// Submarine: the maker paid the user's invoice.
    invoice_paid: bool,
    /// Reverse: the maker took the user's Lightning payment.
    hold_settled: bool,
    reveal: Option<Reveal>,
    /// What the SDK last reported.
    phase: SwapPhase,
    trace: Vec<String>,
}

fn down(what: &str) -> Error {
    Error::HTTPStatusNotSuccess(
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({ "error": what }),
    )
}

impl World {
    fn log(&mut self, line: impl Into<String>) {
        self.trace.push(format!("{}: {}", self.height, line.into()));
    }

    fn fee_floor(&self) -> f64 {
        self.plan
            .fees
            .iter()
            .find(|(when, _)| when.contains(&self.height))
            .map_or(1.0, |(_, rate)| *rate)
    }

    fn chain(&mut self) -> Result<(), Error> {
        let errors = self.plan.chain_errors;
        if self.plan.outage.contains(&self.height) || (self.faulty && self.rng.percent(errors)) {
            return Err(Error::Esplora("connection refused".into()));
        }
        Ok(())
    }

    fn maker_answers(&mut self) -> bool {
        let errors = self.plan.maker_errors;
        !(matches!(self.plan.maker, Maker::GoneFrom(h) if self.height >= h)
            || (self.faulty && self.rng.percent(errors)))
    }

    fn maker_acts(&self) -> bool {
        match self.plan.maker {
            Maker::Honest | Maker::Erratic => true,
            Maker::GoneFrom(h) | Maker::StuckFrom(h) => self.height < h,
        }
    }

    fn cosigns(&self) -> bool {
        self.maker_acts() && self.plan.maker != Maker::Erratic
    }

    fn spender(&self, lockup: usize) -> Option<&Tx> {
        self.txs.iter().find(|tx| tx.inputs.contains(&lockup))
    }

    fn spent_in_a_block(&self, lockup: usize) -> bool {
        self.spender(lockup).is_some_and(|tx| tx.mined.is_some())
    }

    /// Lockup outputs an Esplora lists as unspent.
    fn unspent(&self) -> Vec<usize> {
        (0..self.lockups.len())
            .filter(|i| !self.spent_in_a_block(*i))
            .collect()
    }

    fn broadcast(&mut self, tx: Tx) -> Result<(), Error> {
        let rejected = |why: &str| Error::Esplora(format!("Broadcast rejected (400): {why}"));
        if self.txs.iter().any(|t| t.txid == tx.txid) {
            return Err(rejected("txn-already-known"));
        }
        if tx.locktime > self.height {
            return Err(rejected("non-final"));
        }
        if tx.inputs.iter().any(|i| self.spent_in_a_block(*i)) {
            return Err(rejected("bad-txns-inputs-missingorspent"));
        }
        let conflicts: Vec<String> = tx
            .inputs
            .iter()
            .filter_map(|i| self.spender(*i))
            .map(|t| t.txid.clone())
            .collect();
        if self
            .txs
            .iter()
            .any(|t| conflicts.contains(&t.txid) && t.rate >= tx.rate)
        {
            return Err(rejected("txn-mempool-conflict"));
        }
        self.txs.retain(|t| !conflicts.contains(&t.txid));
        self.log(format!(
            "{:?} {} at {} sat/vB, replacing {conflicts:?}",
            tx.kind, tx.txid, tx.rate
        ));
        self.txs.push(tx);
        Ok(())
    }

    fn maker_spend(&mut self, kind: Kind, inputs: Vec<usize>, locktime: u32) {
        let tx = Tx {
            txid: format!("{kind:?}-{}", self.height),
            kind,
            rate: self.fee_floor() * 1.5,
            inputs,
            locktime,
            mined: None,
        };
        let _ = self.broadcast(tx);
    }

    fn reveal(&mut self, rate: f64) {
        if self.reveal.is_none() {
            let reveal = Reveal {
                tip: self.height,
                rate,
                lockup_mined: self.lockups.iter().any(|l| l.mined.is_some()),
            };
            self.log(format!("preimage revealed: {reveal:?}"));
            self.reveal = Some(reveal);
        }
    }

    /// The next block, then what the maker makes of it.
    fn advance(&mut self) {
        self.height += 1;
        let (height, floor) = (self.height, self.fee_floor());
        let evictions = self.plan.evictions;
        if evictions > 0 && self.faulty && self.rng.percent(evictions) {
            self.log("the mempool drops what is ours");
            self.txs.retain(|t| t.mined.is_some() || !t.kind.ours());
        }
        for tx in &mut self.txs {
            if tx.mined.is_none() && tx.rate >= floor && tx.locktime < height {
                tx.mined = Some(height);
                self.trace.push(format!("{height}: mined {}", tx.txid));
            }
        }
        for lockup in &mut self.lockups {
            lockup.mined.get_or_insert(height);
        }
        if self.reverse {
            self.advance_reverse();
        } else {
            self.advance_submarine();
        }
    }

    fn set_status(&mut self, status: &str) {
        if self.status != status {
            self.log(format!("maker: {status}"));
            self.status = status.into();
        }
    }

    fn advance_submarine(&mut self) {
        for (at, offset) in self.plan.deposits.clone() {
            if at == self.height {
                let amount = self.expected.saturating_add_signed(offset);
                self.log(format!("deposit of {amount}"));
                self.lockups.push(Lockup {
                    amount,
                    mined: None,
                });
            }
        }
        if !self.maker_acts() || self.plan.maker == Maker::Erratic {
            return;
        }
        let claimable = (0..self.lockups.len()).find(|i| self.lockups[*i].amount == self.expected);
        if self.invoice_paid {
            if !self.txs.iter().any(|tx| tx.kind == Kind::MakerClaim) {
                self.maker_spend(Kind::MakerClaim, claimable.into_iter().collect(), 0);
                self.set_status("transaction.claimed");
            }
            return;
        }
        if self.payment_failed {
            return;
        }
        if self.height >= TIMEOUT - 5 {
            self.payment_failed = true;
            self.set_status("swap.expired");
            return;
        }
        let Some(first) = self.lockups.first() else {
            return;
        };
        if first.mined.is_none() {
            self.set_status("transaction.mempool");
        } else if first.amount != self.expected {
            self.payment_failed = true;
            self.set_status("transaction.lockupFailed");
        } else if self.status == "transaction.mempool" {
            self.set_status("transaction.confirmed");
        } else if self.plan.payment_fails {
            self.payment_failed = true;
            self.set_status("invoice.failedToPay");
        } else {
            self.invoice_paid = true;
            self.set_status("transaction.claim.pending");
        }
    }

    fn advance_reverse(&mut self) {
        // Whoever holds the preimage can settle the hold invoice; a maker
        // that stopped still finds the preimage in the claim later on.
        if self.reveal.is_some() && !self.hold_settled {
            self.hold_settled = true;
            self.log("the maker takes the Lightning payment");
            self.set_status("invoice.settled");
        }
        if self.lockups.is_empty() {
            if self.height == START + 1 && self.maker_acts() {
                self.lockups.push(Lockup {
                    amount: self.expected,
                    mined: None,
                });
                self.set_status("transaction.mempool");
            }
            return;
        }
        if self.reveal.is_none() && self.maker_acts() && self.height < TIMEOUT {
            self.set_status("transaction.confirmed");
        }
        // The refund path needs no goodwill: assume it is always taken.
        if self.height >= TIMEOUT && !self.spent_in_a_block(0) {
            self.maker_spend(Kind::MakerRefund, vec![0], TIMEOUT);
            if self.maker_acts() && !self.hold_settled {
                self.set_status("swap.expired");
            }
        }
    }
}

struct SimMaker {
    world: Arc<Mutex<World>>,
    /// Pair cards and create responses.
    cards: FakeMaker,
}

#[macros::async_trait]
impl MakerApi for SimMaker {
    async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
        self.cards.reverse_pairs().await
    }
    async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
        self.cards.submarine_pairs().await
    }
    async fn create_reverse(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error> {
        let mut response = self.cards.create_reverse(req).await?;
        response.timeout_block_height = TIMEOUT;
        self.world.lock().unwrap().expected = response.onchain_amount;
        Ok(response)
    }
    async fn create_submarine(
        &self,
        req: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error> {
        let mut response = self.cards.create_submarine(req).await?;
        response.timeout_block_height = TIMEOUT.into();
        self.world.lock().unwrap().expected = response.expected_amount;
        Ok(response)
    }
    async fn swap_status(&self, _id: &str) -> Result<String, Error> {
        const ANY: [&str; 14] = [
            "transaction.refunded",
            "swap.created",
            "transaction.mempool",
            "transaction.confirmed",
            "invoice.pending",
            "invoice.paid",
            "invoice.settled",
            "transaction.claim.pending",
            "transaction.claimed",
            "transaction.refunded.confirmed",
            "invoice.failedToPay",
            "swap.expired",
            "transaction.failed",
            "something.new",
        ];
        let mut world = self.world.lock().unwrap();
        if !world.maker_answers() {
            return Err(down("maker"));
        }
        if world.plan.maker == Maker::Erratic {
            let any = &ANY[usize::from(!world.plan.reports_refunds)..];
            let status = any[world.rng.below(any.len() as u64) as usize];
            world.set_status(status);
        }
        Ok(world.status.clone())
    }
}

struct SimFlows(Arc<Mutex<World>>);

impl SimFlows {
    fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
}

#[macros::async_trait]
impl SwapFlows for SimFlows {
    fn verify_lockup(&self, _: &SwapRecord, _: &PublicKey, _: &Preimage) -> Result<(), Error> {
        Ok(())
    }

    async fn fee_estimates(&self, _: &SwapRecord) -> Result<BTreeMap<u32, f64>, Error> {
        let mut world = self.world();
        world.chain()?;
        Ok([(2, world.fee_floor() * 1.2)].into_iter().collect())
    }

    async fn sign_claim(
        &self,
        _: &SwapRecord,
        _: &dyn SpendSigner,
        _: &Preimage,
        attempt: &ClaimAttempt<'_>,
    ) -> Result<SignedTx, Error> {
        let rate = attempt.fee_sat_per_vb;
        // Cooperative, then script path; each looks at the chain anew.
        for cooperative in [true, false] {
            let (checked, alone) = {
                let mut world = self.world();
                let checked = world.chain().and_then(|()| {
                    let lockup = world
                        .lockups
                        .first()
                        .ok_or_else(|| Error::Protocol("no lockup output".into()))?;
                    let spend = match world.spender(0) {
                        None => OutputSpend::Unspent,
                        Some(tx) if tx.mined.is_none() => OutputSpend::SpentUnconfirmed,
                        Some(_) => OutputSpend::SpentConfirmed,
                    };
                    let out = attempt.preimage_out();
                    let policy = ClaimPolicy {
                        allow_conflicting_spend: out,
                        ..Default::default()
                    };
                    policy.check(
                        ChainKind::Bitcoin(BitcoinChain::BitcoinTestnet),
                        world.height,
                        Some(OutputStatus {
                            block_height: lockup.mined,
                            spend,
                        }),
                        Some(if out { u32::MAX } else { TIMEOUT }),
                        "lockup:0",
                    )
                });
                (checked, world.plan.claims_alone)
            };
            if let Err(error) = checked {
                if cooperative {
                    continue;
                }
                return Err(error);
            }
            if cooperative {
                if alone || attempt.before_reveal().await.is_err() {
                    continue;
                }
                // A request that gets no answer may still have arrived.
                let mut world = self.world();
                world.reveal(rate);
                if !world.maker_answers() || !world.cosigns() {
                    continue;
                }
            }
            let mut world = self.world();
            return Ok(sign(&mut world, Kind::Claim, rate, vec![0], 0));
        }
        unreachable!("the script path signs or fails")
    }

    async fn sign_refund(
        &self,
        _: &SwapRecord,
        _: &dyn SpendSigner,
        rate: f64,
    ) -> Result<SignedTx, Error> {
        let mut world = self.world();
        world.chain()?;
        let mut inputs = world.unspent();
        if inputs.len() > 1 {
            inputs.retain(|i| world.spender(*i).is_none());
        }
        if world.plan.one_by_one {
            inputs.truncate(1);
        }
        if inputs.is_empty() {
            return Err(Error::Protocol("no lockup output".into()));
        }
        // The maker co-signs only what it will not claim.
        let cooperative = world.maker_answers() && world.cosigns() && world.payment_failed;
        if !cooperative && world.height < TIMEOUT {
            return Err(Error::Locktime("the script path is not open yet".into()));
        }
        let held: u64 = inputs.iter().map(|i| world.lockups[*i].amount).sum();
        if held < 330 {
            return Err(Error::Protocol("below the dust threshold".into()));
        }
        let locktime = if cooperative { 0 } else { TIMEOUT };
        Ok(sign(&mut world, Kind::Refund, rate, inputs, locktime))
    }

    async fn broadcast(&self, _: &SwapRecord, tx: &SignedTx) -> Result<(), Error> {
        let mut world = self.world();
        let signed = world
            .signed
            .iter()
            .find(|t| t.txid == tx.txid)
            .cloned()
            .expect("only signed transactions are broadcast");
        if signed.kind == Kind::Claim {
            // A broadcast that gets no answer may still have arrived.
            world.reveal(signed.rate);
        }
        world.chain()?;
        world.broadcast(signed)?;
        let lost = world.plan.lost_answers;
        if world.faulty && world.rng.percent(lost) {
            return Err(Error::Esplora("the answer was lost".into()));
        }
        Ok(())
    }

    async fn tx_seen(&self, _: &SwapRecord, tx: &SignedTx) -> Result<bool, Error> {
        let mut world = self.world();
        world.chain()?;
        Ok(world.txs.iter().any(|t| t.txid == tx.txid))
    }

    async fn lockup_spender(&self, _: &SwapRecord) -> Result<Option<LockupSpender>, Error> {
        let mut world = self.world();
        world.chain()?;
        let tx = world
            .txs
            .iter()
            .find(|t| t.kind.ours())
            .or_else(|| world.txs.first());
        Ok(tx.map(|t| LockupSpender {
            txid: t.txid.clone(),
            pays_swap: t.kind.ours(),
        }))
    }

    async fn lockup_outputs(&self, _: &SwapRecord) -> Result<LockupOutputs, Error> {
        let mut world = self.world();
        world.chain()?;
        Ok(LockupOutputs {
            left: (0..world.lockups.len()).any(|i| world.spender(i).is_none()),
            taken: world.txs.iter().any(|t| !t.kind.ours()),
        })
    }

    async fn lockup_tip_height(&self, _: &SwapRecord) -> Result<u32, Error> {
        let mut world = self.world();
        world.chain()?;
        Ok(world.height)
    }

    async fn tx_confirmed(&self, _: &SwapRecord, txid: &str) -> Result<bool, Error> {
        let mut world = self.world();
        world.chain()?;
        world
            .txs
            .iter()
            .find(|t| t.txid == txid)
            .map(|t| t.mined.is_some())
            .ok_or_else(|| Error::Generic("Transaction not found".into()))
    }

    async fn lockup_unspent(&self, _: &SwapRecord) -> Result<bool, Error> {
        let mut world = self.world();
        world.chain()?;
        Ok(!world.unspent().is_empty())
    }
}

fn sign(world: &mut World, kind: Kind, rate: f64, inputs: Vec<usize>, locktime: u32) -> SignedTx {
    let txid = format!("{kind:?}-{}", world.signed.len());
    world.signed.push(Tx {
        txid: txid.clone(),
        kind,
        rate,
        inputs,
        locktime,
        mined: None,
    });
    SignedTx {
        hex: txid.clone(),
        txid,
    }
}

/// A store whose writes fail now and then, as a full disk or a process
/// stopped mid-write would have them.
struct SimStore {
    world: Arc<Mutex<World>>,
    inner: MemoryStore,
    armed: AtomicBool,
}

#[macros::async_trait]
impl SwapStore for SimStore {
    async fn get(&self, id: &str) -> Result<Option<SwapRecord>, SwapError> {
        self.inner.get(id).await
    }
    async fn create(&self, record: &SwapRecord) -> Result<bool, SwapError> {
        self.inner.create(record).await
    }
    async fn put(&self, record: &SwapRecord) -> Result<(), SwapError> {
        let fails = {
            let mut world = self.world.lock().unwrap();
            let errors = world.plan.store_errors;
            world.faulty && self.armed.load(Ordering::Relaxed) && world.rng.percent(errors)
        };
        if fails {
            return Err(SwapError::new(SwapErrorCode::StoreFailed, "disk full"));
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

/// How the app treats a swap the SDK calls ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum App {
    /// Follows it to its terminal phase and no further.
    Follows,
    /// Also calls `refund()` on a submarine that ended.
    AlsoRefunds,
}

struct Sim {
    world: Arc<Mutex<World>>,
    store: Arc<SimStore>,
    maker: Arc<SimMaker>,
    flows: Arc<SimFlows>,
}

impl Sim {
    fn new(seed: u64, reverse: bool, plan: Plan) -> Self {
        let world = Arc::new(Mutex::new(World {
            rng: Rng(seed),
            plan,
            faulty: false,
            reverse,
            height: START,
            expected: 0,
            lockups: vec![],
            signed: vec![],
            txs: vec![],
            status: "swap.created".into(),
            payment_failed: false,
            invoice_paid: false,
            hold_settled: false,
            reveal: None,
            phase: SwapPhase::AwaitingFunding,
            trace: vec![],
        }));
        Self {
            store: Arc::new(SimStore {
                world: world.clone(),
                inner: MemoryStore::new(),
                armed: AtomicBool::new(true),
            }),
            maker: Arc::new(SimMaker {
                world: world.clone(),
                cards: FakeMaker::default(),
            }),
            flows: Arc::new(SimFlows(world.clone())),
            world,
        }
    }

    /// A fresh SDK instance over the same store: an app that restarted.
    fn launch(&self) -> KaleidoSwap {
        let options = KaleidoSwapOptions {
            network: Network::Signet,
            store: self.store.clone(),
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
        };
        KaleidoSwap::with_seams(
            options,
            "https://maker.example/v2".into(),
            self.maker.clone(),
            self.flows.clone(),
        )
        .unwrap()
    }

    async fn start(&self, kaleido: &KaleidoSwap) -> Result<String, SwapError> {
        let reverse = self.world.lock().unwrap().reverse;
        let (request, options) = if reverse {
            (
                QuoteRequest {
                    receive: Asset::BtcOnchain,
                    ..reverse_request(50_000)
                },
                StartOptions {
                    destination: Some(REFUND_ADDRESS.into()),
                    ..Default::default()
                },
            )
        } else {
            (
                submarine_request(&fresh_invoice()),
                StartOptions {
                    refund_address: Some(REFUND_ADDRESS.into()),
                    ..Default::default()
                },
            )
        };
        let quote = kaleido.quote(request).await?.quote().unwrap();
        Ok(kaleido.start(&quote, options).await?.id())
    }

    async fn step(&self, kaleido: &KaleidoSwap, id: &str, app: App) -> Result<SwapPhase, String> {
        let swap = kaleido.swap(id).await.map_err(|e| e.to_string())?;
        let ended = swap.phase().is_terminal();
        let submarine = swap.protocol() == Protocol::BoltzSubmarine;
        let result = if ended && submarine && app == App::AlsoRefunds {
            swap.refund().await
        } else {
            swap.tick().await
        };
        let phase = swap.phase();
        let mut world = self.world.lock().unwrap();
        let moved = world.phase != phase;
        world.phase = phase;
        let line = match result {
            Ok(_) => format!("sdk: {}", phase.as_str()),
            Err(e) => format!("sdk: {} ({})", phase.as_str(), e.message),
        };
        if moved
            || std::env::var_os("SIM_SEED").is_some()
            || (!world.faulty && !world.trace.last().is_some_and(|l| l.ends_with(&line)))
        {
            world.log(line);
        }
        if moved {
            check_phase(&world, phase)?;
        }
        check_reveal(&world)?;
        Ok(phase)
    }

    /// Runs the swap through its faults and then a calm stretch well past
    /// the timeout. `Err` is a broken invariant.
    async fn run(&self, app: App) -> Result<(), String> {
        let mut kaleido = self.launch();
        let id = self.start(&kaleido).await.map_err(|e| e.to_string())?;
        self.world.lock().unwrap().faulty = true;
        let mut phase = SwapPhase::AwaitingFunding;
        for block in 0..100 {
            let ticks = {
                let mut world = self.world.lock().unwrap();
                if block == 60 {
                    world.faulty = false;
                    world.log("calm from here on");
                }
                world.advance();
                if world.faulty {
                    1 + world.rng.below(3)
                } else {
                    1
                }
            };
            for _ in 0..ticks {
                phase = self.step(&kaleido, &id, app).await?;
            }
            let restarts = {
                let mut world = self.world.lock().unwrap();
                let restarts = world.plan.restarts;
                world.faulty && world.rng.percent(restarts)
            };
            if restarts {
                kaleido = self.launch();
            }
        }
        check_end(&self.world.lock().unwrap(), phase)
    }

    async fn verdict(self, app: App) -> Result<(), String> {
        let result = self.run(app).await;
        result.map_err(|broken| {
            let world = self.world.lock().unwrap();
            format!(
                "{broken}\n{app:?} {:?}\n  {}",
                world.plan,
                world.trace.join("\n  ")
            )
        })
    }
}

/// What must hold when the SDK moves to a phase.
fn check_phase(world: &World, phase: SwapPhase) -> Result<(), String> {
    let mined = |kind| {
        world
            .txs
            .iter()
            .any(|t| t.kind == kind && t.mined.is_some())
    };
    if phase == SwapPhase::Settled && world.reverse && !mined(Kind::Claim) {
        return Err("settled without a confirmed claim".into());
    }
    if phase == SwapPhase::Settled
        && !world.reverse
        && !world.lockups.is_empty()
        && !world.txs.iter().any(|t| t.kind == Kind::MakerClaim)
    {
        return Err("settled although the maker claimed nothing".into());
    }
    if phase == SwapPhase::Refunded && !world.lockups.is_empty() && !mined(Kind::Refund) {
        return Err("refunded without a confirmed refund".into());
    }
    Ok(())
}

/// The preimage leaves only for a claim that can still win.
fn check_reveal(world: &World) -> Result<(), String> {
    if let Some(reveal) = &world.reveal {
        if !reveal.lockup_mined {
            return Err("preimage revealed against an unconfirmed lockup".into());
        }
        if reveal.tip + ClaimPolicy::BITCOIN_SAFETY_MARGIN_BLOCKS >= TIMEOUT {
            return Err(format!("preimage first revealed at {}", reveal.tip));
        }
        if reveal.rate * spend_vsize(false) as f64 > world.expected as f64 * 0.1 + 1.0 {
            return Err("preimage revealed for a claim over the fee cap".into());
        }
    }
    Ok(())
}

/// Nobody's money may be left behind once everything has calmed down.
fn check_end(world: &World, phase: SwapPhase) -> Result<(), String> {
    if world.reverse {
        let claimed = world
            .txs
            .iter()
            .any(|t| t.kind == Kind::Claim && t.mined.is_some());
        // Cut off from the chain until a block or two before the timeout, a
        // claim may not get there in time whatever the SDK does.
        let cut_off = world.plan.outage.end + 3 > TIMEOUT;
        if world.hold_settled && !claimed && !cut_off {
            return Err("the user paid and received nothing".into());
        }
    } else {
        for (i, lockup) in world.lockups.iter().enumerate() {
            let ok = world.spender(i).is_some_and(|tx| {
                tx.mined.is_some() && (tx.kind == Kind::Refund || world.invoice_paid)
            });
            if !ok {
                return Err(format!("{} sat left at the lockup address", lockup.amount));
            }
        }
    }
    let nothing_locked = world.lockups.is_empty();
    if world.plan.must_end && !phase.is_terminal() && !nothing_locked {
        return Err(format!("still {} at the end", phase.as_str()));
    }
    Ok(())
}

/// Runs `plan` drawn from each seed and reports every distinct way it broke,
/// with the first seed that shows it. `SIM_FROM` and `SIM_SEEDS` choose
/// the range, `SIM_SEED` replays one.
async fn fuzz(reverse: bool, app: App, draw: impl Fn(&mut Rng) -> Plan) {
    let env = |name| std::env::var(name).ok().and_then(|s| s.parse::<u64>().ok());
    let from = env("SIM_FROM").unwrap_or(0);
    let seeds = env("SIM_SEED").map_or(from..from + env("SIM_SEEDS").unwrap_or(150), |s| s..s + 1);
    let mut broken: BTreeMap<String, (u64, u64, String)> = BTreeMap::new();
    for seed in seeds {
        let plan = draw(&mut Rng(!seed));
        if let Err(report) = Sim::new(seed, reverse, plan).verdict(app).await {
            let kind = report.lines().next().unwrap().to_string();
            broken.entry(kind).or_insert((0, seed, report)).0 += 1;
        }
    }
    let summary: Vec<String> = broken
        .values()
        .map(|(count, seed, report)| format!("{count}x, first with SIM_SEED={seed}: {report}"))
        .collect();
    assert!(summary.is_empty(), "\n{}", summary.join("\n\n"));
}

/// Calls that fail now and then, on every side, and restarts.
fn flaky(rng: &mut Rng, maker: Maker) -> Plan {
    Plan {
        maker,
        payment_fails: rng.percent(40),
        maker_errors: rng.below(40),
        chain_errors: rng.below(30),
        lost_answers: rng.below(50),
        store_errors: rng.below(20),
        restarts: rng.below(30),
        ..Default::default()
    }
}

fn one_deposit(rng: &mut Rng) -> Vec<(u32, i64)> {
    let offset = [0, 0, 0, -500, 700][rng.below(5) as usize];
    vec![(START + 1 + rng.below(30) as u32, offset)]
}

fn any_height(rng: &mut Rng) -> u32 {
    START + 1 + rng.below(u64::from(TIMEOUT - START)) as u32
}

#[tokio::test]
async fn sim_submarine_with_an_honest_maker() {
    fuzz(false, App::Follows, |rng| Plan {
        deposits: one_deposit(rng),
        ..flaky(rng, Maker::Honest)
    })
    .await;
}

#[tokio::test]
async fn sim_submarine_with_an_erratic_maker() {
    fuzz(false, App::AlsoRefunds, |rng| Plan {
        deposits: one_deposit(rng),
        ..flaky(rng, Maker::Erratic)
    })
    .await;
}

#[tokio::test]
async fn sim_submarine_with_a_maker_that_stops_answering() {
    fuzz(false, App::Follows, |rng| Plan {
        deposits: one_deposit(rng),
        maker: Maker::GoneFrom(any_height(rng)),
        ..flaky(rng, Maker::Honest)
    })
    .await;
}

#[tokio::test]
async fn sim_submarine_with_a_maker_that_stops_moving() {
    fuzz(false, App::Follows, |rng| Plan {
        deposits: one_deposit(rng),
        maker: Maker::StuckFrom(any_height(rng)),
        ..flaky(rng, Maker::Honest)
    })
    .await;
}

#[tokio::test]
async fn sim_submarine_with_more_than_one_deposit() {
    fuzz(false, App::AlsoRefunds, |rng| {
        let mut deposits = one_deposit(rng);
        for _ in 0..1 + rng.below(2) {
            let offset = [0, 0, -500][rng.below(3) as usize];
            deposits.push((START + 1 + rng.below(55) as u32, offset));
        }
        let maker = [Maker::Honest, Maker::Erratic, stops(rng)][rng.below(3) as usize];
        Plan {
            deposits,
            one_by_one: rng.percent(50),
            ..flaky(rng, maker)
        }
    })
    .await;
}

/// A second deposit does not hold up a swap that worked, and is given back
/// on request once the timelock matured, without changing how it ended.
#[tokio::test]
async fn sim_a_second_deposit_is_refunded_after_the_swap_settled() {
    let sim = Sim::new(
        1,
        false,
        Plan {
            deposits: vec![(START + 1, 0), (START + 3, 0)],
            ..Default::default()
        },
    );
    let kaleido = sim.launch();
    let id = sim.start(&kaleido).await.unwrap();
    let swap = kaleido.swap(&id).await.unwrap();
    for _ in 0..10 {
        sim.world.lock().unwrap().advance();
        swap.tick().await.unwrap();
    }
    assert_eq!(swap.phase(), SwapPhase::Settled);
    let early = swap.refund().await.unwrap_err();
    assert!(early.message.contains("timelock"), "{}", early.message);
    assert_eq!(swap.phase(), SwapPhase::Settled);

    while sim.world.lock().unwrap().height < TIMEOUT {
        sim.world.lock().unwrap().advance();
    }
    assert_eq!(swap.refund().await.unwrap().phase, SwapPhase::Refunding);
    sim.world.lock().unwrap().advance();
    assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Settled);
    let again = swap.refund().await.unwrap();
    assert_eq!(again.phase, SwapPhase::Settled);
    let world = sim.world.lock().unwrap();
    assert!((0..2).all(|i| world.spent_in_a_block(i)));
}

/// A remainder too small to refund does not keep the swap open.
#[tokio::test]
async fn sim_a_remainder_below_dust_does_not_hold_up_the_refund() {
    let sim = Sim::new(
        1,
        false,
        Plan {
            deposits: vec![(START + 1, -500), (START + 2, i64::MIN)],
            one_by_one: true,
            ..Default::default()
        },
    );
    let kaleido = sim.launch();
    let id = sim.start(&kaleido).await.unwrap();
    let swap = kaleido.swap(&id).await.unwrap();
    while sim.world.lock().unwrap().height < TIMEOUT + 5 {
        sim.world.lock().unwrap().advance();
        let _ = swap.tick().await;
    }
    assert_eq!(swap.phase(), SwapPhase::Refunded);
    assert!(swap.record().state.refund_txid.is_some());
    assert_eq!(
        swap.refund().await.unwrap_err().code,
        SwapErrorCode::SwapFailed
    );
    assert_eq!(swap.phase(), SwapPhase::Refunded, "still ends as it did");
    assert!(swap.record().state.refund_txid.is_some());
}

/// Refunded one at a time, both deposits are back before the swap ends.
#[tokio::test]
async fn sim_two_partial_deposits_are_both_refunded_before_the_swap_ends() {
    let sim = Sim::new(
        1,
        false,
        Plan {
            deposits: vec![(START + 1, -500), (START + 2, -600)],
            one_by_one: true,
            ..Default::default()
        },
    );
    let kaleido = sim.launch();
    let id = sim.start(&kaleido).await.unwrap();
    let swap = kaleido.swap(&id).await.unwrap();
    while !swap.phase().is_terminal() {
        sim.world.lock().unwrap().advance();
        let _ = swap.tick().await;
        assert!(sim.world.lock().unwrap().height < TIMEOUT + 10);
    }
    assert_eq!(swap.phase(), SwapPhase::Refunded);
    let world = sim.world.lock().unwrap();
    assert!((0..2).all(|i| world.spent_in_a_block(i)));
}

#[tokio::test]
async fn sim_submarine_deposit_after_the_swap_expired() {
    fuzz(false, App::AlsoRefunds, |rng| Plan {
        deposits: vec![(TIMEOUT - 4 + rng.below(15) as u32, 0)],
        ..flaky(rng, Maker::Honest)
    })
    .await;
}

#[tokio::test]
async fn sim_submarine_through_a_fee_spike() {
    fuzz(false, App::Follows, |rng| {
        let from = any_height(rng);
        Plan {
            fees: vec![(from..from + 25, 5.0 + rng.below(60) as f64)],
            ..flaky(rng, Maker::Honest)
        }
    })
    .await;
}

#[tokio::test]
async fn sim_submarine_with_a_maker_that_reports_a_refund() {
    fuzz(false, App::AlsoRefunds, |rng| Plan {
        deposits: one_deposit(rng),
        reports_refunds: true,
        ..flaky(rng, Maker::Erratic)
    })
    .await;
}

#[tokio::test]
async fn sim_reverse_with_an_honest_maker() {
    fuzz(true, App::Follows, |rng| flaky(rng, Maker::Honest)).await;
}

#[tokio::test]
async fn sim_reverse_with_an_erratic_maker() {
    fuzz(true, App::Follows, |rng| flaky(rng, Maker::Erratic)).await;
}

fn stops(rng: &mut Rng) -> Maker {
    let height = any_height(rng);
    if rng.percent(50) {
        Maker::GoneFrom(height)
    } else {
        Maker::StuckFrom(height)
    }
}

#[tokio::test]
async fn sim_reverse_with_a_maker_that_stops() {
    fuzz(true, App::Follows, |rng| {
        let maker = stops(rng);
        Plan {
            must_end: false,
            ..flaky(rng, maker)
        }
    })
    .await;
}

/// The Lightning payment goes back on its own; the record has to end too.
#[tokio::test]
async fn sim_reverse_ends_although_the_maker_stops() {
    fuzz(true, App::Follows, |rng| {
        let maker = stops(rng);
        flaky(rng, maker)
    })
    .await;
}

#[tokio::test]
async fn sim_reverse_through_a_chain_outage() {
    fuzz(true, App::Follows, |rng| {
        let from = any_height(rng);
        let blocks = 1 + rng.below(45) as u32;
        Plan {
            // A preimage handed out just before an outage that outlasts the
            // timeout is lost whatever the SDK does.
            outage: from..(from + blocks).min(TIMEOUT - 20),
            ..flaky(rng, Maker::Honest)
        }
    })
    .await;
}

/// Handed to the maker shortly before the safety margin, then not signed.
#[tokio::test]
async fn sim_reverse_claim_retried_inside_the_margin() {
    fuzz(true, App::Follows, |rng| Plan {
        outage: START + 1..TIMEOUT - 9 + rng.below(3) as u32,
        ..flaky(rng, Maker::Honest)
    })
    .await;
}

#[tokio::test]
async fn sim_reverse_claim_saved_before_an_outage_past_the_timeout() {
    fuzz(true, App::Follows, |rng| Plan {
        claims_alone: true,
        chain_errors: 30 + rng.below(30),
        outage: START + 3..TIMEOUT - 6 + rng.below(20) as u32,
        ..flaky(rng, Maker::Honest)
    })
    .await;
}

#[tokio::test]
async fn sim_transactions_dropped_from_the_mempool() {
    for reverse in [false, true] {
        fuzz(reverse, App::Follows, |rng| {
            let from = any_height(rng);
            Plan {
                evictions: 10 + rng.below(40),
                fees: vec![(from..from + 20, 2.0 + rng.below(10) as f64)],
                deposits: one_deposit(rng),
                ..flaky(rng, Maker::Honest)
            }
        })
        .await;
    }
}

#[tokio::test]
async fn sim_reverse_through_a_fee_spike() {
    fuzz(true, App::Follows, |rng| {
        let from = any_height(rng);
        Plan {
            fees: vec![(from..TIMEOUT + 5, 2.0 + rng.below(30) as f64)],
            ..flaky(rng, Maker::Honest)
        }
    })
    .await;
}

/// Fees rise twice after the claim went out: it is replaced each time, and
/// never at more than half the lockup.
#[tokio::test]
async fn sim_an_unconfirmed_claim_is_replaced_as_fees_rise() {
    for (fees, confirms) in [([5.0, 30.0], true), ([5.0, 400.0], false)] {
        let sim = Sim::new(
            1,
            true,
            Plan {
                fees: vec![(START + 3..START + 4, fees[0]), (START + 4..200, fees[1])],
                ..Default::default()
            },
        );
        let kaleido = sim.launch();
        let id = sim.start(&kaleido).await.unwrap();
        let swap = kaleido.swap(&id).await.unwrap();
        for _ in 0..12 {
            sim.world.lock().unwrap().advance();
            swap.tick().await.unwrap();
        }
        let world = sim.world.lock().unwrap();
        let claims: Vec<_> = world.signed.iter().map(|t| t.rate).collect();
        assert_eq!(claims[..2], [1.2, 6.0]);
        assert!(claims.windows(2).all(|w| w[1] >= replacement_rate(w[0])));
        let cap = world.expected as f64 * 0.5 / spend_vsize(false) as f64;
        assert!(claims.iter().all(|rate| *rate <= cap), "{claims:?}");
        assert_eq!(world.txs[0].mined.is_some(), confirms);
        let phase = if confirms {
            SwapPhase::Settled
        } else {
            SwapPhase::Claiming
        };
        assert_eq!(swap.phase(), phase, "{claims:?}");
    }
}

/// One plain run each way, so that the fuzz runs above are known to reach
/// the ends they are meant to reach.
#[tokio::test]
async fn sim_plain_runs_end_as_expected() {
    for (reverse, payment_fails, expected) in [
        (true, false, SwapPhase::Settled),
        (false, false, SwapPhase::Settled),
        (false, true, SwapPhase::Refunded),
    ] {
        let sim = Sim::new(
            1,
            reverse,
            Plan {
                payment_fails,
                ..Default::default()
            },
        );
        sim.run(App::Follows).await.unwrap();
        let record = sim.store.list().await.unwrap().remove(0);
        assert_eq!(record.phase, expected);
    }
}

#[tokio::test]
async fn sim_same_seed_same_run() {
    let mut traces = vec![];
    for _ in 0..2 {
        let sim = Sim::new(7, true, flaky(&mut Rng(7), Maker::Erratic));
        let _ = sim.run(App::Follows).await;
        traces.push(sim.world.lock().unwrap().trace.clone());
    }
    assert_eq!(traces[0], traces[1]);
}

/// Fees that no claim could pay under the policy, before anything is paid.
#[tokio::test]
async fn sim_reverse_is_not_started_when_its_claim_would_be_over_the_fee_cap() {
    let sim = Sim::new(
        1,
        true,
        Plan {
            fees: vec![(START..TIMEOUT, 100.0)],
            ..Default::default()
        },
    );
    assert!(sim.start(&sim.launch()).await.is_err());
}

/// `refund()` alone, without a tick having seen the timelock mature.
#[tokio::test]
async fn sim_refund_by_hand_while_the_maker_is_down() {
    let sim = Sim::new(
        1,
        false,
        Plan {
            maker: Maker::GoneFrom(START + 3),
            ..Default::default()
        },
    );
    let kaleido = sim.launch();
    let id = sim.start(&kaleido).await.unwrap();
    let to = |height| {
        let mut world = sim.world.lock().unwrap();
        while world.height < height {
            world.advance();
        }
    };
    to(START + 2);
    let swap = kaleido.swap(&id).await.unwrap();
    swap.tick().await.unwrap();
    to(TIMEOUT - 1);
    assert!(swap.refund().await.is_err());
    to(TIMEOUT);
    assert_eq!(swap.refund().await.unwrap().phase, SwapPhase::Refunding);
    to(TIMEOUT + 1);
    assert_eq!(swap.tick().await.unwrap().phase, SwapPhase::Refunded);
}
