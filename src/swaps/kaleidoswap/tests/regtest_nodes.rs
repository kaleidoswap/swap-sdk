//! The high-level layer over [`DefaultFlows`] and real Bitcoin and Liquid
//! nodes: how claims are replaced and how lockups with several deposits are
//! refunded. The maker is a stand-in that co-signs; Lightning is not there.
//!
//! ```sh
//! regtest/nodes.sh up
//! cargo test --lib regtest_nodes -- --ignored
//! regtest/nodes.sh down
//! ```

use super::*;
use crate::network::esplora::{EsploraBitcoinClient, EsploraLiquidClient};
use crate::network::{BitcoinChain, LiquidChain};
use crate::swaps::wrappers::{SwapScriptCommon, SwapScriptImpl};
use bitcoin::hashes::{hash160, sha256, Hash};
use bitcoin::key::rand::{thread_rng, RngCore};
use elements::encode::Decodable;
use serde_json::json;
use serial_test::serial;
use std::collections::BTreeSet;
use std::io::{Read, Write};

const LOCKUP: u64 = 50_200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum On {
    Bitcoin,
    Liquid,
}

impl On {
    fn name(self) -> &'static str {
        match self {
            On::Bitcoin => "bitcoin",
            On::Liquid => "liquid",
        }
    }
    fn asset(self) -> Asset {
        match self {
            On::Bitcoin => Asset::BtcOnchain,
            On::Liquid => Asset::BtcLiquid,
        }
    }
    fn chain(self) -> ChainKind {
        match self {
            On::Bitcoin => ChainKind::Bitcoin(BitcoinChain::BitcoinRegtest),
            On::Liquid => ChainKind::Liquid(LiquidChain::LiquidRegtest),
        }
    }
    fn esplora(self) -> &'static str {
        match self {
            On::Bitcoin => "http://127.0.0.1:43002",
            On::Liquid => "http://127.0.0.1:43003",
        }
    }

    fn nodes(self, args: &[&str]) -> String {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/regtest/nodes.sh");
        let mut command = std::process::Command::new(script);
        let output = command.arg(self.name()).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "nodes.sh {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }
    fn cli(self, args: &[&str]) -> String {
        self.nodes(&[&["cli"], args].concat())
    }
    fn json(self, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.cli(args)).unwrap()
    }
    fn height(self) -> u32 {
        self.cli(&["getblockcount"]).parse().unwrap()
    }
    fn mempool(self) -> Vec<String> {
        serde_json::from_value(self.json(&["getrawmempool"])).unwrap()
    }

    /// The answer, or nothing while the Esplora is not up.
    async fn get(self, path: &str) -> String {
        match reqwest::get(format!("{}{path}", self.esplora())).await {
            Ok(response) => response.text().await.unwrap_or_default(),
            Err(_) => String::new(),
        }
    }

    /// Waits until the Esplora shows what the node has.
    async fn sync(self) {
        for _ in 0..100 {
            self.nodes(&["sync"]);
            let tip = self.get("/blocks/tip/height").await;
            let shown = self.get("/mempool/txids").await;
            let shown = serde_json::from_str::<BTreeSet<String>>(&shown).ok();
            let held = self.mempool().into_iter().collect();
            if tip == self.height().to_string() && shown == Some(held) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the {} Esplora does not follow its node", self.name());
    }

    async fn mine(self, blocks: u32) {
        let to = self.cli(&["getnewaddress"]);
        self.cli(&["generatetoaddress", &blocks.to_string(), &to]);
        self.sync().await;
    }

    /// The transaction as the Esplora has it.
    async fn tx(self, txid: &str) -> serde_json::Value {
        serde_json::from_str(&self.get(&format!("/tx/{txid}")).await).unwrap()
    }

    /// An address the node's wallet does not know, so the wallet never sends
    /// a payment to it again by itself.
    fn foreign_address(self) -> String {
        let key = random_key();
        match self {
            On::Bitcoin => bitcoin::Address::p2wpkh(
                &bitcoin::CompressedPublicKey(key.public_key()),
                bitcoin::Network::Regtest,
            )
            .to_string(),
            On::Liquid => elements::Address::p2wpkh(
                &bitcoin::PublicKey::new(key.public_key()),
                Some(
                    elements::secp256k1_zkp::PublicKey::from_slice(
                        &random_key().public_key().serialize(),
                    )
                    .unwrap(),
                ),
                &elements::AddressParams::ELEMENTS,
            )
            .to_string(),
        }
    }
}

fn random_key() -> Keypair {
    let mut bytes = [0u8; 32];
    thread_rng().fill_bytes(&mut bytes);
    Keypair::from_seckey_slice(&Secp256k1::new(), &bytes).unwrap()
}

fn invoice(payment_hash: sha256::Hash, sat: u64) -> String {
    lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::Regtest)
        .description("test".into())
        .payment_hash(payment_hash)
        .payment_secret(lightning_invoice::PaymentSecret([7; 32]))
        .duration_since_epoch(Duration::from_secs(unix_now()))
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(sat * 1_000)
        .expiry_time(Duration::from_secs(3600))
        .build_signed(|hash| {
            Secp256k1::new().sign_ecdsa_recoverable(hash, &random_key().secret_key())
        })
        .unwrap()
        .to_string()
}

enum Output {
    Bitcoin(bitcoin::TxOut),
    Liquid(Box<elements::TxOut>),
}

struct Maker {
    on: On,
    key: Keypair,
    status: Mutex<&'static str>,
    down: Mutex<bool>,
    /// Answers, but signs nothing.
    refuses: Mutex<bool>,
    timeout: u32,
    script: Mutex<Option<SwapScriptImpl>>,
    address: Mutex<String>,
    /// Every output at the lockup address, by outpoint.
    deposits: Mutex<HashMap<String, Output>>,
    cosigned: Mutex<u32>,
}

impl Maker {
    fn new(on: On, timeout_in: u32) -> Arc<Self> {
        Arc::new(Self {
            on,
            key: random_key(),
            status: Mutex::new("swap.created"),
            down: Mutex::new(false),
            refuses: Mutex::new(false),
            timeout: on.height() + timeout_in,
            script: Mutex::new(None),
            address: Mutex::new(String::new()),
            deposits: Mutex::new(HashMap::new()),
            cosigned: Mutex::new(0),
        })
    }

    fn reports(&self, status: &'static str) {
        *self.status.lock().unwrap() = status;
    }
    fn goes_down(&self) {
        *self.down.lock().unwrap() = true;
    }
    fn answers(&self) -> Result<(), Error> {
        match *self.down.lock().unwrap() {
            true => Err(Error::HTTPStatusNotSuccess(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                json!({}),
            )),
            false => Ok(()),
        }
    }

    fn tree(
        &self,
        prefix: &str,
        hash: hash160::Hash,
        claim: &str,
        refund: &str,
    ) -> serde_json::Value {
        let version = if self.on == On::Bitcoin { 192 } else { 196 };
        let height = bitcoin::script::Builder::new()
            .push_int(self.timeout.into())
            .into_script()
            .to_hex_string();
        json!({
            "claimLeaf": {"version": version, "output": format!("{prefix}a914{hash}8820{claim}ac")},
            "refundLeaf": {"version": version, "output": format!("20{refund}ad{height}b1")},
        })
    }

    /// Adds what a Liquid swap response carries on top of a Bitcoin one.
    fn complete(&self, mut response: serde_json::Value) -> serde_json::Value {
        if self.on == On::Liquid {
            let asset = LiquidChain::LiquidRegtest.bitcoin().to_string();
            response["blindingKey"] = json!(random_key().display_secret().to_string());
            response["assetId"] = json!(asset);
            response["feeAssetId"] = json!(asset);
        }
        response
    }

    /// The address of a script parsed from a response with a placeholder in
    /// its place.
    fn lockup_address(&self, script: SwapScript) -> String {
        let (script, address) = match script.script {
            SwapScriptImpl::Bitcoin(s) => {
                let mut s = (*s).clone();
                s.funding_addrs = None;
                let address = s.to_address(BitcoinChain::BitcoinRegtest).unwrap();
                (SwapScriptImpl::bitcoin(s), address.to_string())
            }
            SwapScriptImpl::Liquid(s) => {
                let mut s = (*s).clone();
                s.funding_addrs = None;
                let address = s.to_address(LiquidChain::LiquidRegtest).unwrap();
                (SwapScriptImpl::liquid(s), address.to_string())
            }
        };
        *self.script.lock().unwrap() = Some(script);
        *self.address.lock().unwrap() = address.clone();
        address
    }

    /// Pays the lockup address and remembers the output.
    async fn deposit(&self, sat: u64) {
        let address = self.address.lock().unwrap().clone();
        let btc = format!("{:.8}", sat as f64 / 1e8);
        let txid = self.on.cli(&["sendtoaddress", &address, &btc]);
        let hex = self.on.json(&["gettransaction", &txid])["hex"].clone();
        let bytes = hex::decode(hex.as_str().unwrap()).unwrap();
        let mut deposits = self.deposits.lock().unwrap();
        match self.on {
            On::Bitcoin => {
                let script = address
                    .parse::<bitcoin::Address<_>>()
                    .unwrap()
                    .assume_checked()
                    .script_pubkey();
                let tx: bitcoin::Transaction = bitcoin::consensus::deserialize(&bytes).unwrap();
                let vout = tx
                    .output
                    .iter()
                    .position(|o| o.script_pubkey == script)
                    .unwrap();
                deposits.insert(
                    format!("{txid}:{vout}"),
                    Output::Bitcoin(tx.output[vout].clone()),
                );
            }
            On::Liquid => {
                let script = address
                    .parse::<elements::Address>()
                    .unwrap()
                    .script_pubkey();
                let tx = elements::Transaction::consensus_decode(&bytes[..]).unwrap();
                let vout = tx
                    .output
                    .iter()
                    .position(|o| o.script_pubkey == script)
                    .unwrap();
                deposits.insert(
                    format!("{txid}:{vout}"),
                    Output::Liquid(Box::new(tx.output[vout].clone())),
                );
            }
        }
    }

    /// Co-signs input `index` of a transaction that spends the lockup.
    fn cosign(&self, request: &serde_json::Value) -> serde_json::Value {
        let hex = request["transaction"].as_str().unwrap();
        let index = request["index"].as_u64().unwrap() as usize;
        let deposits = self.deposits.lock().unwrap();
        let hash: [u8; 32] = match self.on {
            On::Bitcoin => {
                let tx: bitcoin::Transaction =
                    bitcoin::consensus::encode::deserialize_hex(hex).unwrap();
                let spent: Vec<_> = tx
                    .input
                    .iter()
                    .map(|i| match &deposits[&i.previous_output.to_string()] {
                        Output::Bitcoin(out) => out,
                        Output::Liquid(_) => unreachable!(),
                    })
                    .collect();
                *bitcoin::sighash::SighashCache::new(&tx)
                    .taproot_key_spend_signature_hash(
                        index,
                        &bitcoin::sighash::Prevouts::All(&spent),
                        bitcoin::TapSighashType::Default,
                    )
                    .unwrap()
                    .as_byte_array()
            }
            On::Liquid => {
                let bytes = hex::decode(hex).unwrap();
                let tx = elements::Transaction::consensus_decode(&bytes[..]).unwrap();
                let spent: Vec<_> = tx
                    .input
                    .iter()
                    .map(|i| {
                        let out = &i.previous_output;
                        match &deposits[&format!("{}:{}", out.txid, out.vout)] {
                            Output::Liquid(out) => out.as_ref(),
                            Output::Bitcoin(_) => unreachable!(),
                        }
                    })
                    .collect();
                let genesis = self.on.cli(&["getblockhash", "0"]).parse().unwrap();
                *elements::sighash::SighashCache::new(&tx)
                    .taproot_key_spend_signature_hash(
                        index,
                        &elements::sighash::Prevouts::All(&spent),
                        elements::SchnorrSighashType::Default,
                        genesis,
                    )
                    .unwrap()
                    .as_byte_array()
            }
        };
        let nonce = request["pubNonce"].as_str().unwrap();
        let script = self.script.lock().unwrap();
        let (signature, nonce) = match script.as_ref().unwrap() {
            SwapScriptImpl::Bitcoin(s) => {
                SwapScriptCommon::partial_sign(&**s, &self.key, nonce, &hex::encode(hash))
            }
            SwapScriptImpl::Liquid(s) => {
                SwapScriptCommon::partial_sign(&**s, &self.key, nonce, &hex::encode(hash))
            }
        }
        .unwrap();
        *self.cosigned.lock().unwrap() += 1;
        json!({
            "pubNonce": hex::encode(nonce.serialize()),
            "partialSignature": hex::encode(signature.serialize()),
        })
    }

    /// Serves the co-signing endpoints on a local port.
    fn serve(self: &Arc<Self>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v2", listener.local_addr().unwrap());
        let maker = self.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let body = read_body(&mut stream);
                let refuses = *maker.refuses.lock().unwrap();
                let (code, answer) = if refuses || maker.answers().is_err() {
                    (503, json!({"error": "no signature"}))
                } else {
                    (200, maker.cosign(&body))
                };
                let answer = answer.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            }
        });
        base
    }
}

fn read_body(stream: &mut std::net::TcpStream) -> serde_json::Value {
    let mut request = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let read = stream.read(&mut buf).unwrap();
        request.extend_from_slice(&buf[..read]);
        if let Some(head) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            let body = &request[head + 4..];
            if let Ok(body) = serde_json::from_slice(body) {
                return body;
            }
        }
        if read == 0 {
            return json!(null);
        }
    }
}

#[macros::async_trait]
impl MakerApi for Maker {
    async fn reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
        FakeMaker::default().reverse_pairs().await
    }
    async fn submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
        FakeMaker::default().submarine_pairs().await
    }
    async fn create_reverse(
        &self,
        req: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error> {
        let hash = req.preimage_hash.unwrap();
        let hash160 = hash160::Hash::from_byte_array(
            bitcoin::hashes::ripemd160::Hash::hash(hash.as_byte_array()).to_byte_array(),
        );
        let ours = self.key.x_only_public_key().0.to_string();
        let claim = req.claim_public_key.inner.x_only_public_key().0.to_string();
        let invoice_amount = req.invoice_amount.unwrap();
        let mut response = self.complete(json!({
            "id": "rev-1",
            "invoice": invoice(hash, invoice_amount),
            "swapTree": self.tree("82012088", hash160, &claim, &ours),
            "lockupAddress": self.on.foreign_address(),
            "refundPublicKey": self.key.public_key().to_string(),
            "timeoutBlockHeight": self.timeout,
            "onchainAmount": invoice_amount - 550,
        }));
        let parsed = serde_json::from_value(response.clone()).unwrap();
        let script =
            SwapScript::reverse_from_swap_resp(self.on.chain(), &parsed, req.claim_public_key)?;
        response["lockupAddress"] = json!(self.lockup_address(script));
        Ok(serde_json::from_value(response).unwrap())
    }
    async fn create_submarine(
        &self,
        req: &CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error> {
        let invoice: lightning_invoice::Bolt11Invoice = req.invoice.parse().unwrap();
        let hash = hash160::Hash::from_byte_array(
            bitcoin::hashes::ripemd160::Hash::hash(invoice.payment_hash().as_byte_array())
                .to_byte_array(),
        );
        let ours = self.key.x_only_public_key().0.to_string();
        let refund = req
            .refund_public_key
            .inner
            .x_only_public_key()
            .0
            .to_string();
        let mut response = self.complete(json!({
            "id": "sub-1",
            "acceptZeroConf": false,
            "address": self.on.foreign_address(),
            "bip21": "",
            "claimPublicKey": self.key.public_key().to_string(),
            "expectedAmount": LOCKUP,
            "swapTree": self.tree("", hash, &ours, &refund),
            "timeoutBlockHeight": self.timeout,
        }));
        let parsed = serde_json::from_value(response.clone()).unwrap();
        let script =
            SwapScript::submarine_from_swap_resp(self.on.chain(), &parsed, req.refund_public_key)?;
        response["address"] = json!(self.lockup_address(script));
        Ok(serde_json::from_value(response).unwrap())
    }
    async fn swap_status(&self, _: &str) -> Result<String, Error> {
        self.answers()?;
        Ok(self.status.lock().unwrap().to_string())
    }
}

struct Run {
    on: On,
    maker: Arc<Maker>,
    maker_url: String,
    store: Arc<MemoryStore>,
    passphrase: String,
    /// Where the claim or refund pays.
    payout: String,
    id: String,
}

impl Run {
    async fn new(on: On, reverse: bool, timeout_in: u32) -> Self {
        on.mine(1).await;
        let maker = Maker::new(on, timeout_in);
        let mut run = Self {
            on,
            maker_url: maker.serve(),
            maker,
            store: Arc::new(MemoryStore::new()),
            passphrase: random_key().public_key().to_string(),
            payout: on.foreign_address(),
            id: String::new(),
        };
        let kaleido = run.launch(1.0);
        let (request, options) = if reverse {
            let request = QuoteRequest {
                receive: on.asset(),
                ..reverse_request(50_000)
            };
            let destination = Some(run.payout.clone());
            (
                request,
                StartOptions {
                    destination,
                    ..Default::default()
                },
            )
        } else {
            let invoice = invoice(sha256::Hash::hash(&random_key().secret_bytes()), 50_000);
            let request = QuoteRequest {
                pay: on.asset(),
                ..submarine_request(&invoice)
            };
            let refund_address = Some(run.payout.clone());
            (
                request,
                StartOptions {
                    refund_address,
                    ..Default::default()
                },
            )
        };
        let quote = kaleido.quote(request).await.unwrap().quote().unwrap();
        run.id = kaleido.start(&quote, options).await.unwrap().id();
        run
    }

    /// A fresh SDK instance over the same store, at `rate` sat/vB.
    fn launch(&self, rate: f64) -> KaleidoSwap {
        let signer = MnemonicSigner::from_swap_mnemonic(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            Some(&self.passphrase),
            Network::Regtest,
        );
        let options = KaleidoSwapOptions {
            network: Network::Regtest,
            store: self.store.clone(),
            signer: Arc::new(signer.unwrap()),
            maker_url: None,
            api_key: None,
            bitcoin_esplora_url: None,
            liquid_esplora_url: None,
            poll_interval: None,
            fee_sat_per_vb: Some(rate),
            fee_policy: None,
            quote_ttl: None,
            maker_timeout: None,
            reverse_timeout_headroom: None,
        };
        let api = BoltzApiClientV2::new(self.maker_url.clone(), Some(Duration::from_secs(5)));
        let flows = DefaultFlows::new(
            Arc::new(api.unwrap()),
            EsploraBitcoinClient::new(BitcoinChain::BitcoinRegtest, On::Bitcoin.esplora(), 5),
            EsploraLiquidClient::new(LiquidChain::LiquidRegtest, On::Liquid.esplora(), 5),
        );
        KaleidoSwap::with_seams(
            options,
            self.maker_url.clone(),
            self.maker.clone(),
            Arc::new(flows),
        )
        .unwrap()
    }

    /// One tick of a freshly started app at `rate` sat/vB.
    async fn tick(&self, rate: f64) -> SwapRecord {
        let swap = self.launch(rate).swap(&self.id).await.unwrap();
        let record = swap.tick().await.unwrap();
        self.on.sync().await;
        record
    }

    /// How many inputs `txid` spends, after checking that every one is a
    /// deposit at the lockup and that nothing but our payout is paid.
    async fn spends(&self, txid: &str) -> usize {
        let tx = self.on.tx(txid).await;
        let deposits = self.maker.deposits.lock().unwrap();
        let inputs = tx["vin"].as_array().unwrap();
        for input in inputs {
            let outpoint = format!("{}:{}", input["txid"].as_str().unwrap(), input["vout"]);
            assert!(deposits.contains_key(&outpoint), "{outpoint} is no deposit");
        }
        let script = match self.on {
            On::Bitcoin => self
                .payout
                .parse::<bitcoin::Address<_>>()
                .unwrap()
                .assume_checked()
                .script_pubkey()
                .to_hex_string(),
            On::Liquid => {
                let address: elements::Address = self.payout.parse().unwrap();
                hex::encode(address.script_pubkey().as_bytes())
            }
        };
        let outputs = tx["vout"].as_array().unwrap();
        // A Liquid transaction also lists its fee, an output with no script.
        for output in outputs.iter().filter(|o| o["scriptpubkey"] != json!("")) {
            assert_eq!(output["scriptpubkey"], json!(script));
        }
        inputs.len()
    }

    async fn confirmed(&self, txid: &str) -> bool {
        self.on.tx(txid).await["status"]["confirmed"] == json!(true)
    }

    fn cosigned(&self) -> u32 {
        *self.maker.cosigned.lock().unwrap()
    }

    /// Ticks and mines until the swap ends; the refunds seen on the way.
    async fn follow_refunds(&self, rate: f64) -> (SwapPhase, Vec<String>) {
        let mut refunds = vec![];
        for _ in 0..12 {
            let record = self.tick(rate).await;
            if let Some(txid) = record.state.refund_txid {
                if !refunds.contains(&txid) {
                    refunds.push(txid);
                }
            }
            if record.phase.is_terminal() {
                return (record.phase, refunds);
            }
            self.on.mine(1).await;
        }
        panic!("the swap never ended; refunds so far: {refunds:?}");
    }
}

/// A claim is sent at a low rate, the rate rises, and the node accepts the
/// replacement, which confirms.
async fn claim_is_replaced(cooperative: bool) {
    let run = Run::new(On::Bitcoin, true, 300).await;
    run.maker.deposit(49_450).await;
    run.on.mine(1).await;
    run.maker.reports("transaction.confirmed");
    *run.maker.refuses.lock().unwrap() = !cooperative;
    let first = run.tick(2.0).await;
    assert_eq!(first.phase, SwapPhase::Claiming);
    let first = first.state.claim_txid.unwrap();
    assert!(run.on.mempool().contains(&first));
    assert_eq!(run.cosigned() > 0, cooperative);

    let same = run.tick(2.0).await.state.claim_txid.unwrap();
    assert_eq!(same, first, "an unchanged rate replaces nothing");

    let second = run.tick(10.0).await.state.claim_txid.unwrap();
    assert_ne!(second, first);
    let mempool = run.on.mempool();
    assert!(mempool.contains(&second) && !mempool.contains(&first));
    assert_eq!(run.spends(&second).await, 1);

    run.on.mine(1).await;
    let end = run.tick(10.0).await;
    assert_eq!(end.phase, SwapPhase::Settled);
    assert_eq!(end.state.claim_txid, Some(second.clone()));
    assert!(run.confirmed(&second).await);
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(bitcoin)]
async fn a_cooperative_claim_is_replaced_when_fees_rise() {
    claim_is_replaced(true).await;
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(bitcoin)]
async fn a_script_path_claim_is_replaced_when_fees_rise() {
    claim_is_replaced(false).await;
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(liquid)]
async fn a_liquid_claim_settles() {
    let run = Run::new(On::Liquid, true, 2_000).await;
    run.maker.deposit(49_450).await;
    run.on.mine(1).await;
    run.maker.reports("transaction.confirmed");
    let claim = run.tick(0.1).await.state.claim_txid.unwrap();
    assert_eq!(run.spends(&claim).await, 1);
    run.on.mine(1).await;
    assert_eq!(run.tick(0.1).await.phase, SwapPhase::Settled);
}

/// Three deposits, all refunded: in one transaction on Bitcoin, one by one
/// on Liquid.
async fn every_deposit_is_refunded(on: On, maker_down: bool) {
    let run = Run::new(on, false, 20).await;
    for sat in [LOCKUP, 30_000, 20_000] {
        run.maker.deposit(sat).await;
    }
    run.on.mine(1).await;
    if maker_down {
        run.maker.goes_down();
        let swap = run.launch(1.0).swap(&run.id).await.unwrap();
        assert!(
            swap.tick().await.is_err(),
            "nothing to do before the timeout"
        );
        assert!(run.on.mempool().is_empty());
        run.on.mine(20).await;
    } else {
        run.maker.reports("invoice.failedToPay");
    }
    let (phase, refunds) = run.follow_refunds(1.0).await;
    assert_eq!(phase, SwapPhase::Refunded);
    assert_eq!(run.cosigned() > 0, !maker_down);
    let mut spent = 0;
    for refund in &refunds {
        assert!(run.confirmed(refund).await);
        spent += run.spends(refund).await;
    }
    assert_eq!(spent, 3);
    assert_eq!(refunds.len(), if on == On::Bitcoin { 1 } else { 3 });
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(bitcoin)]
async fn every_bitcoin_deposit_is_refunded() {
    every_deposit_is_refunded(On::Bitcoin, false).await;
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(bitcoin)]
async fn every_bitcoin_deposit_is_refunded_with_the_maker_down() {
    every_deposit_is_refunded(On::Bitcoin, true).await;
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(liquid)]
async fn every_liquid_deposit_is_refunded() {
    every_deposit_is_refunded(On::Liquid, false).await;
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(liquid)]
async fn every_liquid_deposit_is_refunded_with_the_maker_down() {
    every_deposit_is_refunded(On::Liquid, true).await;
}

/// A deposit that arrives while the first refund waits for its block gets a
/// refund of its own.
#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(bitcoin)]
async fn a_deposit_after_the_refund_is_refunded_too() {
    let run = Run::new(On::Bitcoin, false, 20).await;
    run.maker.deposit(LOCKUP).await;
    run.on.mine(1).await;
    run.maker.reports("invoice.failedToPay");
    let first = run.tick(1.0).await.state.refund_txid.unwrap();
    run.maker.deposit(30_000).await;
    run.on.sync().await;
    let (phase, refunds) = run.follow_refunds(1.0).await;
    assert_eq!(phase, SwapPhase::Refunded);
    assert_eq!(refunds.len(), 2);
    assert_eq!(refunds[0], first);
    for refund in &refunds {
        assert!(run.confirmed(refund).await);
        assert_eq!(run.spends(refund).await, 1);
    }
}

/// The node forgets an unconfirmed refund; it is signed again, at the rate
/// of the day, and confirms.
async fn a_dropped_refund_is_sent_again(on: On, maker_down: bool) {
    let (low, high) = if on == On::Bitcoin {
        (1.0, 5.0)
    } else {
        (0.1, 0.3)
    };
    let run = Run::new(on, false, 20).await;
    run.maker.deposit(LOCKUP).await;
    run.on.mine(1).await;
    if maker_down {
        run.maker.goes_down();
        run.on.mine(20).await;
    } else {
        run.maker.reports("invoice.failedToPay");
    }
    let first = run.tick(low).await.state.refund_txid.unwrap();
    assert!(run.on.mempool().contains(&first));

    run.on.nodes(&["drop-mempool"]);
    run.on.sync().await;
    assert!(run.on.mempool().is_empty());

    let (phase, refunds) = run.follow_refunds(high).await;
    assert_eq!(phase, SwapPhase::Refunded);
    assert_eq!(refunds.len(), 1);
    assert_ne!(refunds[0], first, "signed again at the new rate");
    assert!(run.confirmed(&refunds[0]).await);
    assert_eq!(run.spends(&refunds[0]).await, 1);
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(bitcoin)]
async fn a_dropped_bitcoin_refund_is_sent_again() {
    a_dropped_refund_is_sent_again(On::Bitcoin, false).await;
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(bitcoin)]
async fn a_dropped_bitcoin_refund_is_sent_again_with_the_maker_down() {
    a_dropped_refund_is_sent_again(On::Bitcoin, true).await;
}

#[macros::async_test]
#[ignore = "needs regtest/nodes.sh up"]
#[serial(liquid)]
async fn a_dropped_liquid_refund_is_sent_again() {
    a_dropped_refund_is_sent_again(On::Liquid, false).await;
}
