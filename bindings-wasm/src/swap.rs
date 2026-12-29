// ============================================================================
// Swap-script + claim/refund transaction construction (client-side crypto).
//
// wasm-bindgen async methods can't take `&ExportedType` args (the Future would
// outlive the JS-side borrow), so construct/broadcast take primitives + a params
// object and rebuild the chain/boltz clients internally. Per-swap keys come from
// `WasmSwapMasterKey.deriveSwapKey` (returns { publicKey, secretKey } hex).
// ============================================================================

use crate::convert::*;
use crate::network::{build_chain, build_chain_client, parse_network};
use ::kaleidoswap::bitcoin::hex::DisplayHex as _;
use ::kaleidoswap::bitcoin::secp256k1::{Keypair, Secp256k1, SecretKey};
use ::kaleidoswap::bitcoin::PublicKey;
use ::kaleidoswap::boltz::{
    BoltzApiClientV2, ChainSwapDetails, CreateReverseResponse, CreateSubmarineResponse, Side,
};
use ::kaleidoswap::fees::Fee;
use ::kaleidoswap::swaps::liquid::{
    FundedLiquidPset, PreparedLiquidSpend as CorePreparedLiquidSpend,
};
use ::kaleidoswap::swaps::rgb::{
    ColoredRgbPsbt, FinalizedRgbSpend as CoreFinalizedRgbSpend,
    PreparedRgbSpend as CorePreparedRgbSpend, RgbCooperativeRefund as CoreRgbCooperativeRefund,
    RgbCooperativeRefundRequest, RgbCooperativeRefundResponse,
    RgbSpendFunding as CoreRgbSpendFunding,
};
use ::kaleidoswap::swaps::{
    BtcLikeTransaction as CoreBtcLikeTransaction, ChainClient as CoreChainClient,
    LiquidPsetParams as CoreLiquidPsetParams, RgbPsbtParams as CoreRgbPsbtParams,
    SwapScript as CoreSwapScript, SwapTransactionParams, TransactionOptions,
};
use ::kaleidoswap::util::secrets::Preimage as CorePreimage;
use std::str::FromStr as _;
use wasm_bindgen::prelude::*;

// Name the argument these parse. The upstream messages say nothing about which
// input they came from, and some say nothing at all: a public key that is
// well-formed hex of the right length but not a point on the curve renders as the
// bare string "string error".

fn parse_pubkey_arg(hex: &str, param: &str) -> Result<PublicKey, JsValue> {
    PublicKey::from_str(hex)
        .map_err(|e| arg_err(format!("argument `{param}` is not a hex public key: {e}")))
}

fn parse_secret_key_arg(hex: &str, param: &str) -> Result<SecretKey, JsValue> {
    SecretKey::from_str(hex)
        .map_err(|e| arg_err(format!("argument `{param}` is not a hex secret key: {e}")))
}

fn parse_preimage_arg(hex: &str, param: &str) -> Result<CorePreimage, JsValue> {
    CorePreimage::from_str(hex)
        .map_err(|e| arg_err(format!("argument `{param}` is not a hex preimage: {e}")))
}

fn build_fee(sat_per_vb: Option<f64>, absolute_sat: Option<u64>) -> Result<Fee, JsValue> {
    match (sat_per_vb, absolute_sat) {
        (Some(r), None) => Ok(Fee::Relative(r)),
        (None, Some(a)) => Ok(Fee::Absolute(a)),
        _ => Err(arg_err(
            "provide exactly one of feeSatPerVb or feeAbsoluteSat",
        )),
    }
}

fn default_true() -> bool {
    true
}

/// Parameters for building a claim/refund transaction (a plain JS object).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TxParams {
    output_address: String,
    swap_id: String,
    /// Per-swap key secret (hex), e.g. from `deriveSwapKey(index).secretKey`.
    keys_secret_hex: String,
    boltz_base_url: String,
    #[serde(default)]
    boltz_timeout_secs: Option<u64>,
    network: String,
    #[serde(default)]
    bitcoin_esplora_url: Option<String>,
    #[serde(default)]
    liquid_esplora_url: Option<String>,
    #[serde(default)]
    esplora_timeout_secs: Option<u64>,
    #[serde(default)]
    fee_sat_per_vb: Option<f64>,
    #[serde(default)]
    fee_absolute_sat: Option<u64>,
    #[serde(default = "default_true")]
    cooperative: bool,
    #[serde(default)]
    swap_auth: Option<String>,
    #[serde(default)]
    claim_lockup: Option<ClaimLockup>,
    #[serde(default, flatten)]
    claim_policy: ClaimPolicyParams,
}

/// Claim policy fields shared by `TxParams` and `LiquidPsetParams`: what the
/// chain source must show before a claim reveals the preimage.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ClaimPolicyParams {
    #[serde(default)]
    min_confirmations: Option<u32>,
    #[serde(default)]
    allow_zero_conf: Option<bool>,
    #[serde(default)]
    claim_safety_margin_blocks: Option<u32>,
    #[serde(default)]
    allow_conflicting_spend: Option<bool>,
}

impl ClaimPolicyParams {
    fn apply(&self, options: TransactionOptions) -> TransactionOptions {
        let defaults = ::kaleidoswap::swaps::ClaimPolicy::default();
        options.with_claim_policy(::kaleidoswap::swaps::ClaimPolicy {
            min_confirmations: self.min_confirmations.unwrap_or(defaults.min_confirmations),
            allow_zero_conf: self.allow_zero_conf.unwrap_or(defaults.allow_zero_conf),
            claim_safety_margin_blocks: self.claim_safety_margin_blocks,
            allow_conflicting_spend: self
                .allow_conflicting_spend
                .unwrap_or(defaults.allow_conflicting_spend),
        })
    }
}

#[derive(serde::Deserialize)]
struct ClaimLockup {
    chain: String,
    hex: String,
    txid: String,
}

impl ClaimLockup {
    fn transaction(&self) -> Result<CoreBtcLikeTransaction, JsValue> {
        let tx = match self.chain.as_str() {
            "bitcoin" => CoreBtcLikeTransaction::from_hex_bitcoin(&self.hex),
            "liquid" => CoreBtcLikeTransaction::from_hex_liquid(&self.hex),
            _ => return Err(arg_err("claimLockup.chain must be bitcoin or liquid")),
        }
        .map_err(core_err)?;
        let txid = match &tx {
            CoreBtcLikeTransaction::Bitcoin(tx) => tx.compute_txid().to_string(),
            CoreBtcLikeTransaction::Liquid(tx) => tx.txid().to_string(),
        };
        if txid != self.txid {
            return Err(arg_err("claimLockup hex does not match its trusted txid"));
        }
        Ok(tx)
    }
}

impl TxParams {
    fn claim_options(&self, options: TransactionOptions) -> Result<TransactionOptions, JsValue> {
        let options = self.claim_policy.apply(options);
        match &self.claim_lockup {
            Some(lockup) => Ok(options.with_existing_lockup_tx(lockup.transaction()?)),
            None => Ok(options),
        }
    }
    fn keypair(&self) -> Result<Keypair, JsValue> {
        Self::keypair_from(&self.keys_secret_hex, "keysSecretHex")
    }
    pub(crate) fn keypair_from(secret_hex: &str, param: &str) -> Result<Keypair, JsValue> {
        let sk = parse_secret_key_arg(secret_hex, param)?;
        Ok(Keypair::from_secret_key(&Secp256k1::new(), &sk))
    }
    fn chain_client(&self) -> Result<CoreChainClient, JsValue> {
        build_chain_client(
            &self.network,
            &self.bitcoin_esplora_url,
            &self.liquid_esplora_url,
            self.esplora_timeout_secs,
        )
    }
    fn boltz(&self) -> Result<::kaleidoswap::boltz::BoltzApiClientV2, JsValue> {
        ::kaleidoswap::boltz::BoltzApiClientV2::new(
            self.boltz_base_url.clone(),
            self.boltz_timeout_secs.map(std::time::Duration::from_secs),
        )
        .map_err(core_err)
    }
}

/// Parameters for preparing a caller-funded Liquid PSET (a plain JS object).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiquidPsetParams {
    output_address: String,
    swap_id: String,
    max_fee: u64,
    quoted_fee_cap: u64,
    boltz_base_url: String,
    #[serde(default)]
    boltz_timeout_secs: Option<u64>,
    network: String,
    liquid_esplora_url: String,
    #[serde(default)]
    esplora_timeout_secs: Option<u64>,
    /// Optional serialized Liquid lockup transaction.
    #[serde(default)]
    lockup_tx_hex: Option<String>,
    #[serde(default, flatten)]
    claim_policy: ClaimPolicyParams,
}

impl LiquidPsetParams {
    fn options(&self) -> Result<Option<TransactionOptions>, JsValue> {
        let options = self.claim_policy.apply(TransactionOptions::default());
        Ok(Some(match &self.lockup_tx_hex {
            Some(hex) => options
                .with_lockup_tx(CoreBtcLikeTransaction::from_hex_liquid(hex).map_err(core_err)?),
            None => options,
        }))
    }

    fn chain_client(&self) -> Result<CoreChainClient, JsValue> {
        build_chain_client(
            &self.network,
            &None,
            &Some(self.liquid_esplora_url.clone()),
            self.esplora_timeout_secs,
        )
    }

    fn boltz(&self) -> Result<::kaleidoswap::boltz::BoltzApiClientV2, JsValue> {
        ::kaleidoswap::boltz::BoltzApiClientV2::new(
            self.boltz_base_url.clone(),
            self.boltz_timeout_secs.map(std::time::Duration::from_secs),
        )
        .map_err(core_err)
    }
}

/// Funding mode of an RGB PSBT, represented by a discriminated JS object.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum RgbSpendFunding {
    #[serde(rename_all = "camelCase")]
    HtlcValue {
        fee_rate_sat_vb: u64,
    },
    CallerInputs,
}

impl From<RgbSpendFunding> for CoreRgbSpendFunding {
    fn from(funding: RgbSpendFunding) -> Self {
        match funding {
            RgbSpendFunding::HtlcValue { fee_rate_sat_vb } => Self::HtlcValue { fee_rate_sat_vb },
            RgbSpendFunding::CallerInputs => Self::CallerInputs,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RgbPsbtParams {
    output_address: String,
    funding: RgbSpendFunding,
    max_fee: u64,
    swap_id: String,
    boltz_base_url: String,
    boltz_timeout_secs: Option<u64>,
    network: String,
    bitcoin_esplora_url: String,
    esplora_timeout_secs: Option<u64>,
    lockup_tx_hex: String,
}

/// A reconstructed swap script; builds the claim/refund transactions.
#[wasm_bindgen]
pub struct SwapScript {
    inner: CoreSwapScript,
}

#[wasm_bindgen]
impl SwapScript {
    /// Rebuild from a swapRestore entry and the key derived at its keyIndex.
    /// Chain swaps require `side` ("lockup" | "claim"); omit it otherwise.
    #[wasm_bindgen(js_name = fromRestored)]
    pub fn from_restored(
        restored_swap: JsValue,
        our_pubkey_hex: StringArg,
        network: StringArg,
        side: Option<StringArg>,
    ) -> Result<SwapScript, JsValue> {
        let network = parse_network(&str_arg(network, "network")?)?;
        let pk = parse_pubkey_arg(&str_arg(our_pubkey_hex, "ourPubkeyHex")?, "ourPubkeyHex")?;
        let side = opt_str_arg(side, "side")?
            .map(|side| match side.as_str() {
                "lockup" => Ok(Side::Lockup),
                "claim" => Ok(Side::Claim),
                other => Err(arg_err(format!("unknown side: {other}"))),
            })
            .transpose()?;
        let restored = from_js(restored_swap)?;
        Ok(SwapScript {
            inner: CoreSwapScript::from_restored(network, &restored, pk, side).map_err(core_err)?,
        })
    }

    /// Reconstruct from a submarine-swap create response.
    /// `chainKind` is "bitcoin" | "liquid"; `ourPubkeyHex` is the refund pubkey.
    #[wasm_bindgen(js_name = fromSubmarine)]
    pub fn from_submarine(
        chain_kind: StringArg,
        network: StringArg,
        response: JsValue,
        our_pubkey_hex: StringArg,
    ) -> Result<SwapScript, JsValue> {
        let chain_kind = str_arg(chain_kind, "chainKind")?;
        let network = str_arg(network, "network")?;
        let our_pubkey_hex = str_arg(our_pubkey_hex, "ourPubkeyHex")?;
        let chain = build_chain(&chain_kind, &network)?;
        let resp: CreateSubmarineResponse = from_js(response)?;
        let pk = parse_pubkey_arg(&our_pubkey_hex, "ourPubkeyHex")?;
        Ok(SwapScript {
            inner: CoreSwapScript::submarine_from_swap_resp(chain, &resp, pk).map_err(core_err)?,
        })
    }

    /// Reconstruct from a reverse-swap create response (`ourPubkeyHex` = claim pubkey).
    #[wasm_bindgen(js_name = fromReverse)]
    pub fn from_reverse(
        chain_kind: StringArg,
        network: StringArg,
        response: JsValue,
        our_pubkey_hex: StringArg,
    ) -> Result<SwapScript, JsValue> {
        let chain_kind = str_arg(chain_kind, "chainKind")?;
        let network = str_arg(network, "network")?;
        let our_pubkey_hex = str_arg(our_pubkey_hex, "ourPubkeyHex")?;
        let chain = build_chain(&chain_kind, &network)?;
        let resp: CreateReverseResponse = from_js(response)?;
        let pk = parse_pubkey_arg(&our_pubkey_hex, "ourPubkeyHex")?;
        Ok(SwapScript {
            inner: CoreSwapScript::reverse_from_swap_resp(chain, &resp, pk).map_err(core_err)?,
        })
    }

    /// Reconstruct from chain-swap details. `side` is "lockup" | "claim".
    #[wasm_bindgen(js_name = fromChain)]
    pub fn from_chain(
        chain_kind: StringArg,
        network: StringArg,
        side: StringArg,
        chain_swap_details: JsValue,
        our_pubkey_hex: StringArg,
    ) -> Result<SwapScript, JsValue> {
        let chain_kind = str_arg(chain_kind, "chainKind")?;
        let network = str_arg(network, "network")?;
        let side = str_arg(side, "side")?;
        let our_pubkey_hex = str_arg(our_pubkey_hex, "ourPubkeyHex")?;
        let chain = build_chain(&chain_kind, &network)?;
        let side = match side.to_lowercase().as_str() {
            "lockup" => Side::Lockup,
            "claim" => Side::Claim,
            other => return Err(arg_err(format!("unknown side: {other}"))),
        };
        let details: ChainSwapDetails = from_js(chain_swap_details)?;
        let pk = parse_pubkey_arg(&our_pubkey_hex, "ourPubkeyHex")?;
        Ok(SwapScript {
            inner: CoreSwapScript::chain_from_swap_resp(chain, side, details, pk)
                .map_err(core_err)?,
        })
    }

    /// Build the claim transaction. `preimageHex` is the swap preimage
    /// (e.g. `derivePreimage(index).preimage`); `params` is a `TxParams` object.
    ///
    /// Note: for **chain-swap** claims set `params.cooperative = false`. This is
    /// the script-spend path. `TxParams` cannot carry the lockup script and
    /// refund key that a cooperative chain claim signs against, so reach the
    /// cheaper MuSig2 keyspend through `constructCooperativeClaim` rather than
    /// through this method. Submarine and reverse cooperative claims need
    /// nothing extra and work with the default `cooperative = true`.
    #[wasm_bindgen(js_name = constructClaim)]
    pub async fn construct_claim(
        &self,
        preimage_hex: StringArg,
        params: JsValue,
    ) -> Result<BtcLikeTransaction, JsValue> {
        let preimage_hex = str_arg(preimage_hex, "preimageHex")?;
        let p: TxParams = from_js(params)?;
        let chain_client = p.chain_client()?;
        let boltz = p.boltz()?;
        let preimage = parse_preimage_arg(&preimage_hex, "preimageHex")?;
        let tx_params = SwapTransactionParams {
            keys: p.keypair()?,
            output_address: p.output_address.clone(),
            fee: build_fee(p.fee_sat_per_vb, p.fee_absolute_sat)?,
            swap_id: p.swap_id.clone(),
            chain_client: &chain_client,
            boltz_api: &boltz,
            options: Some({
                let options =
                    p.claim_options(TransactionOptions::default().with_cooperative(p.cooperative))?;
                match &p.swap_auth {
                    Some(auth) => options.with_swap_auth(auth.clone()),
                    None => options,
                }
            }),
        };
        let tx = self
            .inner
            .construct_claim(&preimage, tx_params)
            .await
            .map_err(core_err)?;
        Ok(BtcLikeTransaction { inner: tx })
    }

    /// Claim an L-USDT lockup that carries an L-BTC claim-fee output, paying
    /// the network fee from it: the wallet needs no L-BTC. `feeOutputSat` is
    /// the create response's `claimFeeOutput.amount`. `params` is a
    /// `TxParams`; its fee fields and `cooperative` are ignored (the claim
    /// is script-path and pays the whole fee output). `feeOutputSat` is a
    /// bigint.
    #[wasm_bindgen(js_name = constructLiquidFeeOutputClaim)]
    pub async fn construct_liquid_fee_output_claim(
        &self,
        preimage_hex: StringArg,
        fee_output_sat: BigIntArg,
        params: JsValue,
    ) -> Result<BtcLikeTransaction, JsValue> {
        let preimage_hex = str_arg(preimage_hex, "preimageHex")?;
        let fee_output_sat = opt_u64_arg(Some(fee_output_sat), "feeOutputSat")?
            .filter(|sat| *sat > 0)
            .ok_or_else(|| arg_err("feeOutputSat must be a positive bigint"))?;
        let p: TxParams = from_js(params)?;
        let chain_client = p.chain_client()?;
        let boltz = p.boltz()?;
        let preimage = parse_preimage_arg(&preimage_hex, "preimageHex")?;
        let tx_params = SwapTransactionParams {
            keys: p.keypair()?,
            output_address: p.output_address.clone(),
            // Ignored: the claim pays the whole fee output.
            fee: Fee::Absolute(0),
            swap_id: p.swap_id.clone(),
            chain_client: &chain_client,
            boltz_api: &boltz,
            options: Some(p.claim_options(TransactionOptions::default().with_cooperative(false))?),
        };
        let tx = self
            .inner
            .construct_liquid_fee_output_claim(&preimage, fee_output_sat, tx_params)
            .await
            .map_err(core_err)?;
        Ok(BtcLikeTransaction { inner: tx })
    }

    /// Build a **cooperative** chain-swap claim (MuSig2 keyspend).
    ///
    /// `lockupScript` is our own lockup side, i.e.
    /// `SwapScript.fromChain(chainKind, network, "lockup", lockupDetails, ourPubkey)`
    /// — the cooperative path signs a temporary refund against it to obtain the
    /// server's signature for the claim, which is why `constructClaim` alone
    /// cannot do this and documents `cooperative = false` for chain swaps.
    ///
    /// `refundKeysSecretHex` is the swap's **refund** key, the counterpart of the
    /// `refundPublicKey` the swap was created with. It is a separate argument from
    /// `params.keysSecretHex` (the claim key) because a chain swap carries two
    /// independent keys, and the temporary refund is partial-signed with this one.
    /// Passing the claim key here when the two differ yields a partial signature
    /// the server rejects.
    ///
    /// The keyspend witness is much smaller than the script path's, and
    /// `feeSatPerVb` is applied to it correctly — the fee is computed against a
    /// stubbed cooperative witness, so a rate needs no adjustment for this path.
    ///
    /// `params.cooperative` is rejected if set to `false`: this method is the
    /// cooperative path by construction, and honoring the flag is what
    /// `constructClaim` is for.
    #[wasm_bindgen(js_name = constructCooperativeClaim)]
    pub async fn construct_cooperative_claim(
        &self,
        preimage_hex: StringArg,
        params: JsValue,
        lockup_script: &SwapScript,
        refund_keys_secret_hex: StringArg,
    ) -> Result<BtcLikeTransaction, JsValue> {
        let preimage_hex = str_arg(preimage_hex, "preimageHex")?;
        let refund_keys_secret_hex = str_arg(refund_keys_secret_hex, "refundKeysSecretHex")?;
        let p: TxParams = from_js(params)?;
        if !p.cooperative {
            return Err(arg_err(
                "constructCooperativeClaim cannot honor cooperative = false; \
                 use constructClaim for a script-path chain claim",
            ));
        }
        let chain_client = p.chain_client()?;
        let boltz = p.boltz()?;
        let preimage = parse_preimage_arg(&preimage_hex, "preimageHex")?;
        let keys = p.keypair()?;
        let refund_keys = TxParams::keypair_from(&refund_keys_secret_hex, "refundKeysSecretHex")?;
        let tx_params = SwapTransactionParams {
            keys,
            output_address: p.output_address.clone(),
            fee: build_fee(p.fee_sat_per_vb, p.fee_absolute_sat)?,
            swap_id: p.swap_id.clone(),
            chain_client: &chain_client,
            boltz_api: &boltz,
            options: Some(
                p.claim_options(
                    TransactionOptions::default()
                        .with_chain_claim(refund_keys, lockup_script.inner.clone()),
                )?,
            ),
        };
        let tx = self
            .inner
            .construct_claim(&preimage, tx_params)
            .await
            .map_err(core_err)?;
        Ok(BtcLikeTransaction { inner: tx })
    }

    /// Build the refund transaction (after the timelock, or cooperatively).
    #[wasm_bindgen(js_name = constructRefund)]
    pub async fn construct_refund(&self, params: JsValue) -> Result<BtcLikeTransaction, JsValue> {
        let p: TxParams = from_js(params)?;
        let chain_client = p.chain_client()?;
        let boltz = p.boltz()?;
        let tx_params = SwapTransactionParams {
            keys: p.keypair()?,
            output_address: p.output_address.clone(),
            fee: build_fee(p.fee_sat_per_vb, p.fee_absolute_sat)?,
            swap_id: p.swap_id.clone(),
            chain_client: &chain_client,
            boltz_api: &boltz,
            options: Some({
                let options = TransactionOptions::default().with_cooperative(p.cooperative);
                match p.swap_auth {
                    Some(auth) => options.with_swap_auth(auth),
                    None => options,
                }
            }),
        };
        let tx = self
            .inner
            .construct_refund(tx_params)
            .await
            .map_err(core_err)?;
        Ok(BtcLikeTransaction { inner: tx })
    }

    /// Prepare an RGB reverse claim. The RGB wallet must color it before signing.
    #[wasm_bindgen(js_name = prepareRgbClaim)]
    pub async fn prepare_rgb_claim(&self, params: JsValue) -> Result<PreparedRgbSpend, JsValue> {
        self.prepare_rgb_spend(params, true, false).await
    }

    /// Prepare an RGB submarine refund, optionally funded by wallet BTC inputs.
    #[wasm_bindgen(js_name = prepareRgbRefund)]
    pub async fn prepare_rgb_refund(&self, params: JsValue) -> Result<PreparedRgbSpend, JsValue> {
        self.prepare_rgb_spend(params, false, false).await
    }

    #[wasm_bindgen(js_name = prepareRgbCooperativeRefund)]
    pub async fn prepare_rgb_cooperative_refund(
        &self,
        params: JsValue,
    ) -> Result<PreparedRgbSpend, JsValue> {
        self.prepare_rgb_spend(params, false, true).await
    }

    /// Prepare an L-USDT claim PSET. The returned object pins the swap intent
    /// and must be retained until `finalizeClaim` is called.
    #[wasm_bindgen(js_name = prepareLiquidClaim)]
    pub async fn prepare_liquid_claim(
        &self,
        params: JsValue,
    ) -> Result<PreparedLiquidSpend, JsValue> {
        let p: LiquidPsetParams = from_js(params)?;
        let chain_client = p.chain_client()?;
        let boltz = p.boltz()?;
        let options = p.options()?;
        let prepared = self
            .inner
            .prepare_liquid_claim(CoreLiquidPsetParams {
                output_address: p.output_address,
                max_fee: p.max_fee,
                quoted_fee_cap: p.quoted_fee_cap,
                swap_id: p.swap_id,
                chain_client: &chain_client,
                boltz_api: &boltz,
                options,
            })
            .await
            .map_err(core_err)?;
        Ok(PreparedLiquidSpend { inner: prepared })
    }

    /// Prepare an L-USDT refund PSET.
    #[wasm_bindgen(js_name = prepareLiquidRefund)]
    pub async fn prepare_liquid_refund(
        &self,
        params: JsValue,
    ) -> Result<PreparedLiquidSpend, JsValue> {
        let p: LiquidPsetParams = from_js(params)?;
        let chain_client = p.chain_client()?;
        let boltz = p.boltz()?;
        let options = p.options()?;
        let prepared = self
            .inner
            .prepare_liquid_refund(CoreLiquidPsetParams {
                output_address: p.output_address,
                max_fee: p.max_fee,
                quoted_fee_cap: p.quoted_fee_cap,
                swap_id: p.swap_id,
                chain_client: &chain_client,
                boltz_api: &boltz,
                options,
            })
            .await
            .map_err(core_err)?;
        Ok(PreparedLiquidSpend { inner: prepared })
    }
}

impl SwapScript {
    async fn prepare_rgb_spend(
        &self,
        params: JsValue,
        claim: bool,
        cooperative: bool,
    ) -> Result<PreparedRgbSpend, JsValue> {
        let p: RgbPsbtParams = from_js(params)?;
        let chain_client = build_chain_client(
            &p.network,
            &Some(p.bitcoin_esplora_url),
            &None,
            p.esplora_timeout_secs,
        )?;
        let boltz = BoltzApiClientV2::new(
            p.boltz_base_url,
            p.boltz_timeout_secs.map(std::time::Duration::from_secs),
        )
        .map_err(core_err)?;
        let lockup_tx = CoreBtcLikeTransaction::from_hex_bitcoin(&p.lockup_tx_hex)
            .map_err(core_err)?
            .as_bitcoin()
            .cloned()
            .expect("Bitcoin decoder returns a Bitcoin transaction");
        let params = CoreRgbPsbtParams {
            output_address: p.output_address,
            funding: p.funding.into(),
            max_fee: p.max_fee,
            swap_id: p.swap_id,
            chain_client: &chain_client,
            boltz_api: &boltz,
            lockup_tx,
        };
        let inner = if claim {
            self.inner.prepare_rgb_claim(params).await
        } else if cooperative {
            self.inner.prepare_rgb_cooperative_refund(params).await
        } else {
            self.inner.prepare_rgb_refund(params).await
        }
        .map_err(core_err)?;
        Ok(PreparedRgbSpend { inner })
    }
}

/// Immutable RGB spend intent: funding is frozen before RGB coloring.
#[wasm_bindgen]
pub struct PreparedRgbSpend {
    inner: CorePreparedRgbSpend,
}

#[wasm_bindgen]
impl PreparedRgbSpend {
    pub fn template(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.template())
    }

    /// Return a new spend that pins the wallet's funded, still uncolored PSBT.
    pub fn fund(&self, funded_psbt: StringArg) -> Result<PreparedRgbSpend, JsValue> {
        let funded_psbt = str_arg(funded_psbt, "fundedPsbt")?;
        Ok(Self {
            inner: self.inner.fund(&funded_psbt).map_err(core_err)?,
        })
    }

    #[wasm_bindgen(js_name = beginCooperativeRefund)]
    pub fn begin_cooperative_refund(
        &self,
        colored_psbt: JsValue,
        keys_secret_hex: StringArg,
        swap_id: StringArg,
    ) -> Result<RgbCooperativeRefund, JsValue> {
        let colored = from_js(colored_psbt)?;
        let secret = str_arg(keys_secret_hex, "keysSecretHex")?;
        let keys = TxParams::keypair_from(&secret, "keysSecretHex")?;
        let id = str_arg(swap_id, "swapId")?;
        let session = self
            .inner
            .begin_cooperative_refund(colored, &keys, &id)
            .map_err(core_err)?;
        let request = session.request();
        Ok(RgbCooperativeRefund {
            inner: Some(session),
            request,
        })
    }

    #[wasm_bindgen(js_name = finalizeClaim)]
    pub fn finalize_claim(
        &self,
        colored_psbt: JsValue,
        keys_secret_hex: StringArg,
        preimage_hex: StringArg,
    ) -> Result<JsValue, JsValue> {
        let colored: ColoredRgbPsbt = from_js(colored_psbt)?;
        let secret = str_arg(keys_secret_hex, "keysSecretHex")?;
        let keys = TxParams::keypair_from(&secret, "keysSecretHex")?;
        let preimage = str_arg(preimage_hex, "preimageHex")?;
        let preimage = parse_preimage_arg(&preimage, "preimageHex")?;
        finalized_rgb_to_js(
            self.inner
                .finalize_claim(colored, &keys, &preimage)
                .map_err(core_err)?,
        )
    }

    #[wasm_bindgen(js_name = finalizeRefund)]
    pub fn finalize_refund(
        &self,
        colored_psbt: JsValue,
        keys_secret_hex: StringArg,
    ) -> Result<JsValue, JsValue> {
        let colored: ColoredRgbPsbt = from_js(colored_psbt)?;
        let secret = str_arg(keys_secret_hex, "keysSecretHex")?;
        let keys = TxParams::keypair_from(&secret, "keysSecretHex")?;
        finalized_rgb_to_js(
            self.inner
                .finalize_refund(colored, &keys)
                .map_err(core_err)?,
        )
    }
}

/// One-use MuSig2 session; secret nonces never cross the JS boundary.
#[wasm_bindgen]
pub struct RgbCooperativeRefund {
    inner: Option<CoreRgbCooperativeRefund>,
    request: RgbCooperativeRefundRequest,
}

#[wasm_bindgen]
impl RgbCooperativeRefund {
    pub fn request(&self) -> Result<JsValue, JsValue> {
        to_js(&self.request)
    }

    pub fn complete(
        &mut self,
        response: JsValue,
        keys_secret_hex: StringArg,
    ) -> Result<JsValue, JsValue> {
        let response: RgbCooperativeRefundResponse = from_js(response)?;
        let secret = str_arg(keys_secret_hex, "keysSecretHex")?;
        let keys = TxParams::keypair_from(&secret, "keysSecretHex")?;
        let session = self
            .inner
            .take()
            .ok_or_else(|| JsValue::from_str("RGB signing session already consumed"))?;
        finalized_rgb_to_js(session.complete(response, &keys).map_err(core_err)?)
    }
}

fn finalized_rgb_to_js(spend: CoreFinalizedRgbSpend) -> Result<JsValue, JsValue> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Metadata {
        psbt: String,
        swap_input_index: u32,
    }
    let result = to_js(&Metadata {
        psbt: spend.psbt.to_string(),
        swap_input_index: spend.swap_input_index,
    })?;
    let transaction = spend
        .transaction
        .map(|tx| {
            JsValue::from(BtcLikeTransaction {
                inner: CoreBtcLikeTransaction::bitcoin(tx),
            })
        })
        .unwrap_or(JsValue::NULL);
    js_sys::Reflect::set(&result, &JsValue::from_str("transaction"), &transaction)
        .map_err(|e| internal_err(format!("RGB finalized transaction: {e:?}")))?;
    Ok(result)
}

/// Immutable L-USDT spend intent returned by `prepareLiquidClaim` or
/// `prepareLiquidRefund`.
#[wasm_bindgen]
pub struct PreparedLiquidSpend {
    inner: CorePreparedLiquidSpend,
}

#[wasm_bindgen]
impl PreparedLiquidSpend {
    /// Return the base64 PSET template and its pinned asset/amount/fee metadata.
    pub fn template(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.template())
    }

    /// Validate the funded PSET and add only the swap input's claim witness.
    #[wasm_bindgen(js_name = finalizeClaim)]
    pub async fn finalize_claim(
        &self,
        funded_pset: JsValue,
        keys_secret_hex: StringArg,
        preimage_hex: StringArg,
    ) -> Result<BtcLikeTransaction, JsValue> {
        let keys_secret_hex = str_arg(keys_secret_hex, "keysSecretHex")?;
        let preimage_hex = str_arg(preimage_hex, "preimageHex")?;
        let funded: FundedLiquidPset = from_js(funded_pset)?;
        let secret = parse_secret_key_arg(&keys_secret_hex, "keysSecretHex")?;
        let keys = Keypair::from_secret_key(&Secp256k1::new(), &secret);
        let preimage = parse_preimage_arg(&preimage_hex, "preimageHex")?;
        let tx = self
            .inner
            .finalize_claim(funded, &keys, &preimage)
            .await
            .map_err(core_err)?;
        Ok(BtcLikeTransaction {
            inner: CoreBtcLikeTransaction::liquid(tx),
        })
    }

    /// Validate the funded PSET and add only the swap input's refund witness.
    #[wasm_bindgen(js_name = finalizeRefund)]
    pub fn finalize_refund(
        &self,
        funded_pset: JsValue,
        keys_secret_hex: StringArg,
    ) -> Result<BtcLikeTransaction, JsValue> {
        let keys_secret_hex = str_arg(keys_secret_hex, "keysSecretHex")?;
        let funded: FundedLiquidPset = from_js(funded_pset)?;
        let secret = parse_secret_key_arg(&keys_secret_hex, "keysSecretHex")?;
        let keys = Keypair::from_secret_key(&Secp256k1::new(), &secret);
        let tx = self
            .inner
            .finalize_refund(funded, &keys)
            .map_err(core_err)?;
        Ok(BtcLikeTransaction {
            inner: CoreBtcLikeTransaction::liquid(tx),
        })
    }
}

/// A signed Bitcoin/Liquid transaction produced by claim/refund construction.
#[wasm_bindgen]
pub struct BtcLikeTransaction {
    inner: CoreBtcLikeTransaction,
}

#[wasm_bindgen]
impl BtcLikeTransaction {
    /// Rebuild a saved transaction without signing, changing fees or broadcasting.
    /// Pass the chain saved with the hex; the encoding is never auto-detected.
    /// Keep the original network and Esplora endpoint for a later `broadcast`.
    #[wasm_bindgen(js_name = fromHex)]
    pub fn from_hex(
        hex: StringArg,
        chain: TransactionChainArg,
    ) -> Result<BtcLikeTransaction, JsValue> {
        let hex = str_arg(hex, "hex")?;
        let chain = JsValue::from(chain)
            .as_string()
            .ok_or_else(|| arg_err("argument `chain` must be 'bitcoin' or 'liquid'"))?;
        let inner = match chain.as_str() {
            "bitcoin" => CoreBtcLikeTransaction::from_hex_bitcoin(&hex),
            "liquid" => CoreBtcLikeTransaction::from_hex_liquid(&hex),
            _ => return Err(arg_err("argument `chain` must be 'bitcoin' or 'liquid'")),
        }
        .map_err(|error| {
            arg_err(format!(
                "argument `hex` is not a valid {chain} transaction: {error}"
            ))
        })?;
        let restored = Self { inner };
        // Refuse encodings that the parser would normalize. Safe rebroadcast
        // requires the serialized bytes (including witnesses) to stay identical.
        if !hex.eq_ignore_ascii_case(&restored.hex()) {
            return Err(arg_err(
                "argument `hex` must use canonical transaction encoding",
            ));
        }
        Ok(restored)
    }

    /// The transaction serialized as hex.
    pub fn hex(&self) -> String {
        match &self.inner {
            CoreBtcLikeTransaction::Bitcoin(tx) => {
                ::kaleidoswap::bitcoin::consensus::serialize(tx).to_lower_hex_string()
            }
            CoreBtcLikeTransaction::Liquid(tx) => {
                ::kaleidoswap::elements::encode::serialize(tx).to_lower_hex_string()
            }
        }
    }

    /// The transaction id.
    pub fn txid(&self) -> String {
        match &self.inner {
            CoreBtcLikeTransaction::Bitcoin(tx) => tx.compute_txid().to_string(),
            CoreBtcLikeTransaction::Liquid(tx) => tx.txid().to_string(),
        }
    }

    /// Broadcast via an Esplora backend, returning the txid.
    pub async fn broadcast(
        &self,
        network: StringArg,
        bitcoin_esplora_url: Option<StringArg>,
        liquid_esplora_url: Option<StringArg>,
        esplora_timeout_secs: Option<u64>,
    ) -> Result<String, JsValue> {
        let network = str_arg(network, "network")?;
        let bitcoin_esplora_url = opt_str_arg(bitcoin_esplora_url, "bitcoinEsploraUrl")?;
        let liquid_esplora_url = opt_str_arg(liquid_esplora_url, "liquidEsploraUrl")?;
        let cc = build_chain_client(
            &network,
            &bitcoin_esplora_url,
            &liquid_esplora_url,
            esplora_timeout_secs,
        )?;
        cc.broadcast_tx(&self.inner).await.map_err(core_err)
    }
}
