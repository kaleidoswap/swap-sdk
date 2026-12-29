// ============================================================================
// KaleidoSwap — the high-level surface. `quote`, `start`, `resume` over the
// core phase machine (`kaleidoswap::kaleidoswap`); this section only
// carries values across the boundary.
//
// The store and the signer are JS objects the application provides:
//   store  = { get(id) -> record | undefined, create(record) -> boolean,
//              put(record), list() -> record[], nextIndex() -> bigint | number }
//              (each may return a Promise)
//   signer = { publicKey(index) -> hex, derivePreimage(index) -> { preimage },
//              signSchnorr(index, sighash) -> hex,
//              musigNonce(index, session) -> hex,
//              musigPartialSign(index, session, ourNonce, theirNonce) -> hex }
// Records cross the store as plain JSON-compatible objects (numbers, no
// bigint) so `JSON.stringify` and IndexedDB both take them unchanged.
// ============================================================================

use crate::convert::*;
use crate::network::parse_network;
use crate::util::DerivedPreimage;
use ::kaleidoswap::bitcoin::hex::DisplayHex as _;
use ::kaleidoswap::bitcoin::secp256k1::Keypair;
use ::kaleidoswap::kaleidoswap as hl;
use ::kaleidoswap::partner::ApiKey;
use ::kaleidoswap::util::secrets::{Preimage, SwapMasterKey};
use std::str::FromStr as _;
use std::sync::Arc;
use wasm_bindgen::prelude::*;

/// A swap signer over a swap mnemonic held in memory, in the shape the
/// KaleidoSwap `signer` option takes. Hex in, hex out; a MuSig2 session is
/// `{ pubkeys: [hex, hex], tweak, sighash }`.
#[wasm_bindgen]
pub struct WasmMnemonicSigner {
    master: SwapMasterKey,
    nonces: ::kaleidoswap::swaps::signing::MusigNonces,
}

#[derive(serde::Deserialize)]
struct JsMusigSession {
    pubkeys: Vec<String>,
    tweak: String,
    sighash: String,
}

fn parse_hex32(hex: &str, what: &str) -> Result<[u8; 32], JsValue> {
    hex_decode_bytes(hex)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| arg_err(format!("{what} must be 32 bytes of hex")))
}

fn parse_musig_session(
    value: JsValue,
) -> Result<::kaleidoswap::swaps::signing::MusigSession, JsValue> {
    let session: JsMusigSession = serde_wasm_bindgen::from_value(value).map_err(arg_err)?;
    let [a, b] = <[String; 2]>::try_from(session.pubkeys)
        .map_err(|_| arg_err("a MuSig2 session has two public keys"))?;
    let key =
        |hex: &str| ::kaleidoswap::bitcoin::secp256k1::PublicKey::from_str(hex).map_err(arg_err);
    Ok(::kaleidoswap::swaps::signing::MusigSession {
        pubkeys: [key(&a)?, key(&b)?],
        tweak: parse_hex32(&session.tweak, "tweak")?,
        sighash: parse_hex32(&session.sighash, "sighash")?,
    })
}

fn parse_public_nonce(
    hex: &str,
) -> Result<::kaleidoswap::kaleidoswap::musig::PublicNonce, JsValue> {
    ::kaleidoswap::kaleidoswap::musig::PublicNonce::from_str(hex)
        .map_err(|e| arg_err(format!("public nonce: {e:?}")))
}

#[wasm_bindgen]
impl WasmMnemonicSigner {
    #[wasm_bindgen(constructor)]
    pub fn new(
        mnemonic: StringArg,
        passphrase: Option<StringArg>,
        network: StringArg,
    ) -> Result<WasmMnemonicSigner, JsValue> {
        let mnemonic = str_arg(mnemonic, "mnemonic")?;
        let passphrase = opt_str_arg(passphrase, "passphrase")?;
        let network = str_arg(network, "network")?;
        let master = SwapMasterKey::from_mnemonic(
            &mnemonic,
            passphrase.as_deref(),
            parse_network(&network)?,
        )
        .map_err(core_err)?;
        Ok(WasmMnemonicSigner {
            master,
            nonces: Default::default(),
        })
    }

    fn keys(&self, index: u64) -> Result<Keypair, JsValue> {
        self.master.derive_swapkey(index).map_err(core_err)
    }

    /// The compressed public key of swap `index`.
    #[wasm_bindgen(js_name = publicKey)]
    pub fn public_key(&self, index: u64) -> Result<String, JsValue> {
        Ok(self.keys(index)?.public_key().to_string())
    }

    /// The preimage of swap `index`, as `{ preimage, sha256, hash160 }` hex.
    #[wasm_bindgen(js_name = derivePreimage)]
    pub fn derive_preimage(&self, index: u64) -> Result<JsValue, JsValue> {
        let p = Preimage::from_swap_key(&self.keys(index)?);
        let preimage = p
            .to_string()
            .ok_or_else(|| internal_err("derived preimage has no bytes"))?;
        to_js(&DerivedPreimage {
            preimage,
            sha256: p.sha256.to_string(),
            hash160: p.hash160.to_string(),
        })
    }

    /// A BIP340 signature by the untweaked key of swap `index` over a
    /// 32-byte Taproot script-path sighash.
    #[wasm_bindgen(js_name = signSchnorr)]
    pub fn sign_schnorr(&self, index: u64, sighash: StringArg) -> Result<String, JsValue> {
        let sighash = parse_hex32(&str_arg(sighash, "sighash")?, "sighash")?;
        Ok(::kaleidoswap::swaps::signing::sign_schnorr(&self.keys(index)?, sighash).to_string())
    }

    /// Starts a MuSig2 signature for `session`: generates and keeps a secret
    /// nonce and returns the public nonce.
    #[wasm_bindgen(js_name = musigNonce)]
    pub fn musig_nonce(&self, index: u64, session: JsValue) -> Result<String, JsValue> {
        let session = parse_musig_session(session)?;
        let nonce = self
            .nonces
            .generate(&self.keys(index)?, &session)
            .map_err(core_err)?;
        Ok(nonce.serialize().to_lower_hex_string())
    }

    /// Finishes it: the partial signature, spending the secret nonce behind
    /// `ourNonce`.
    #[wasm_bindgen(js_name = musigPartialSign)]
    pub fn musig_partial_sign(
        &self,
        index: u64,
        session: JsValue,
        our_nonce: StringArg,
        their_nonce: StringArg,
    ) -> Result<String, JsValue> {
        let session = parse_musig_session(session)?;
        let partial = self
            .nonces
            .sign(
                &self.keys(index)?,
                &session,
                &parse_public_nonce(&str_arg(our_nonce, "ourNonce")?)?,
                &parse_public_nonce(&str_arg(their_nonce, "theirNonce")?)?,
            )
            .map_err(core_err)?;
        Ok(partial.serialize().to_lower_hex_string())
    }
}

/// wasm32-unknown-unknown is single-threaded; a `JsValue` never leaves the
/// thread that made it. The core traits ask for `Send + Sync` because the
/// native build is multi-threaded, and this is the one place that promise is
/// made for a JS handle.
struct JsHandle(JsValue);
unsafe impl Send for JsHandle {}
unsafe impl Sync for JsHandle {}

async fn call_js(target: &JsValue, method: &str, args: &[JsValue]) -> Result<JsValue, String> {
    let f = js_sys::Reflect::get(target, &JsValue::from_str(method))
        .ok()
        .and_then(|f| f.dyn_into::<js_sys::Function>().ok())
        .ok_or_else(|| format!("{method} is not a function on the provided object"))?;
    let array = js_sys::Array::new();
    for a in args {
        array.push(a);
    }
    let out = js_sys::Reflect::apply(&f, target, &array).map_err(|e| format!("{method}: {e:?}"))?;
    let out = if out.has_type::<js_sys::Promise>() {
        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(out))
            .await
            .map_err(|e| format!("{method}: {e:?}"))?
    } else {
        out
    };
    Ok(out)
}

fn plain_record(record: &hl::SwapRecord) -> Result<JsValue, String> {
    // A plain JS object, numbers and no `bigint`: `serde_json::Value`'s maps
    // would otherwise cross as `Map`s, which `JSON.stringify` writes as `{}`
    // and which have no `.id`. Every number in a record is a sat amount, a
    // block height, an index or a Unix time — all inside 2^53.
    let value = serde_json::to_value(record).map_err(|e| e.to_string())?;
    let ser = serde_wasm_bindgen::Serializer::new().serialize_maps_as_objects(true);
    serde::Serialize::serialize(&value, &ser).map_err(|e| e.to_string())
}

fn record_from_plain(value: JsValue) -> Result<hl::SwapRecord, String> {
    let value: serde_json::Value =
        serde_wasm_bindgen::from_value(value).map_err(|e| e.to_string())?;
    serde_json::from_value(value).map_err(|e| e.to_string())
}

fn hl_store_err(e: impl std::fmt::Display) -> hl::SwapError {
    hl::SwapError::new(hl::SwapErrorCode::StoreFailed, e.to_string())
}

fn hl_signer_err(e: impl std::fmt::Display) -> hl::SwapError {
    hl::SwapError::new(hl::SwapErrorCode::SwapFailed, e.to_string())
}

struct JsStore(JsHandle);

#[async_trait::async_trait(?Send)]
impl hl::SwapStore for JsStore {
    async fn get(&self, id: &str) -> Result<Option<hl::SwapRecord>, hl::SwapError> {
        let out = call_js(&self.0 .0, "get", &[JsValue::from_str(id)])
            .await
            .map_err(hl_store_err)?;
        if out.is_undefined() || out.is_null() {
            return Ok(None);
        }
        record_from_plain(out).map(Some).map_err(hl_store_err)
    }
    async fn create(&self, record: &hl::SwapRecord) -> Result<bool, hl::SwapError> {
        let value = plain_record(record).map_err(hl_store_err)?;
        let out = call_js(&self.0 .0, "create", &[value])
            .await
            .map_err(hl_store_err)?;
        out.as_bool()
            .ok_or_else(|| hl_store_err("create() must return a boolean"))
    }
    async fn put(&self, record: &hl::SwapRecord) -> Result<(), hl::SwapError> {
        let value = plain_record(record).map_err(hl_store_err)?;
        call_js(&self.0 .0, "put", &[value])
            .await
            .map_err(hl_store_err)?;
        Ok(())
    }
    async fn list(&self) -> Result<Vec<hl::SwapRecord>, hl::SwapError> {
        let out = call_js(&self.0 .0, "list", &[])
            .await
            .map_err(hl_store_err)?;
        let array = out
            .dyn_into::<js_sys::Array>()
            .map_err(|_| hl_store_err("list() must return an array"))?;
        array
            .iter()
            .map(|v| record_from_plain(v).map_err(hl_store_err))
            .collect()
    }
    async fn next_index(&self) -> Result<u64, hl::SwapError> {
        let out = call_js(&self.0 .0, "nextIndex", &[])
            .await
            .map_err(hl_store_err)?;
        if let Some(n) = out.as_f64() {
            // 2^53 - 1: above it a number no longer names one integer, so an
            // index that large must come as a bigint.
            if n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0 {
                return Ok(n as u64);
            }
        }
        if let Ok(big) = out.clone().dyn_into::<js_sys::BigInt>() {
            if let Ok(n) = u64::try_from(big) {
                return Ok(n);
            }
        }
        Err(hl_store_err(
            "nextIndex() must return a nonnegative integer",
        ))
    }
}

struct JsSigner(JsHandle);

fn string_field(value: &JsValue, field: &str) -> Result<String, String> {
    js_sys::Reflect::get(value, &JsValue::from_str(field))
        .ok()
        .and_then(|v| v.as_string())
        .ok_or_else(|| format!("missing string field {field}"))
}

fn js_session(session: &hl::MusigSession) -> Result<JsValue, String> {
    let value = serde_json::json!({
        "pubkeys": session.pubkeys.iter().map(|k| k.to_string()).collect::<Vec<_>>(),
        "tweak": session.tweak.to_lower_hex_string(),
        "sighash": session.sighash.to_lower_hex_string(),
    });
    let ser = serde_wasm_bindgen::Serializer::new().serialize_maps_as_objects(true);
    serde::Serialize::serialize(&value, &ser).map_err(|e| e.to_string())
}

async fn js_string(signer: &JsSigner, method: &str, args: &[JsValue]) -> Result<String, String> {
    call_js(&signer.0 .0, method, args)
        .await?
        .as_string()
        .ok_or_else(|| format!("{method}() must return a hex string"))
}

#[async_trait::async_trait(?Send)]
impl hl::SwapSigner for JsSigner {
    async fn public_key(
        &self,
        index: u64,
    ) -> Result<::kaleidoswap::bitcoin::secp256k1::PublicKey, hl::SwapError> {
        let hex = js_string(self, "publicKey", &[JsValue::from(index)])
            .await
            .map_err(hl_signer_err)?;
        ::kaleidoswap::bitcoin::secp256k1::PublicKey::from_str(&hex).map_err(hl_signer_err)
    }
    async fn derive_preimage(&self, index: u64) -> Result<Preimage, hl::SwapError> {
        let out = call_js(&self.0 .0, "derivePreimage", &[JsValue::from(index)])
            .await
            .map_err(hl_signer_err)?;
        let hex = string_field(&out, "preimage").map_err(hl_signer_err)?;
        let bytes = hex_decode_bytes(&hex).map_err(hl_signer_err)?;
        Preimage::from_vec(bytes).map_err(|e| hl_signer_err(format!("{e:?}")))
    }
    async fn sign_schnorr(
        &self,
        index: u64,
        sighash: [u8; 32],
    ) -> Result<::kaleidoswap::bitcoin::secp256k1::schnorr::Signature, hl::SwapError> {
        let args = [
            JsValue::from(index),
            JsValue::from_str(&sighash.to_lower_hex_string()),
        ];
        let hex = js_string(self, "signSchnorr", &args)
            .await
            .map_err(hl_signer_err)?;
        ::kaleidoswap::bitcoin::secp256k1::schnorr::Signature::from_str(&hex).map_err(hl_signer_err)
    }
    async fn musig_nonce(
        &self,
        index: u64,
        session: &hl::MusigSession,
    ) -> Result<hl::musig::PublicNonce, hl::SwapError> {
        let args = [
            JsValue::from(index),
            js_session(session).map_err(hl_signer_err)?,
        ];
        let hex = js_string(self, "musigNonce", &args)
            .await
            .map_err(hl_signer_err)?;
        hl::musig::PublicNonce::from_str(&hex).map_err(|e| hl_signer_err(format!("{e:?}")))
    }
    async fn musig_partial_sign(
        &self,
        index: u64,
        session: &hl::MusigSession,
        our_nonce: &hl::musig::PublicNonce,
        their_nonce: &hl::musig::PublicNonce,
    ) -> Result<hl::musig::PartialSignature, hl::SwapError> {
        let args = [
            JsValue::from(index),
            js_session(session).map_err(hl_signer_err)?,
            JsValue::from_str(&our_nonce.serialize().to_lower_hex_string()),
            JsValue::from_str(&their_nonce.serialize().to_lower_hex_string()),
        ];
        let hex = js_string(self, "musigPartialSign", &args)
            .await
            .map_err(hl_signer_err)?;
        hl::musig::PartialSignature::from_str(&hex).map_err(|e| hl_signer_err(format!("{e:?}")))
    }
}

fn hex_decode_bytes(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd-length hex".into());
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

fn hl_err(e: hl::SwapError) -> JsValue {
    let error = js_sys::Error::new(&e.message);
    let code = serde_json::to_value(e.code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", e.code));
    set_code(&error, &code);
    if let Some(id) = &e.swap_id {
        let _ = js_sys::Reflect::set(
            error.as_ref(),
            &JsValue::from_str("swapId"),
            &JsValue::from_str(id),
        );
    }
    error.into()
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct KaleidoSwapJsOptions {
    network: String,
    maker_url: Option<String>,
    bitcoin_esplora_url: Option<String>,
    liquid_esplora_url: Option<String>,
    poll_interval_ms: Option<u64>,
    fee_sat_per_vb: Option<f64>,
    fee_policy: Option<hl::FeePolicy>,
    quote_ttl_ms: Option<u64>,
    maker_timeout_ms: Option<u64>,
    reverse_timeout_headroom: Option<hl::ReverseTimeoutHeadroom>,
    api_key: Option<String>,
}

/// Refuses a key of the nested option `name` that is not one of `known`:
/// serde-wasm-bindgen reads only a struct's declared fields, so a
/// misspelled one would otherwise pass as "keep the default".
fn check_option_keys(options: &JsValue, name: &str, known: &[&str]) -> Result<(), JsValue> {
    let value =
        js_sys::Reflect::get(options, &JsValue::from_str(name)).unwrap_or(JsValue::UNDEFINED);
    if !value.is_object() {
        return Ok(());
    }
    for key in js_sys::Object::keys(value.unchecked_ref::<js_sys::Object>()).iter() {
        let key = key.as_string().unwrap_or_default();
        if !known.contains(&key.as_str()) {
            return Err(arg_err(format!(
                "{name}.{key} is not an option; expected one of {}",
                known.join(", ")
            )));
        }
    }
    Ok(())
}

/// `new KaleidoSwap({ network, store, signer, makerUrl?, bitcoinEsploraUrl?,
/// liquidEsploraUrl?, pollIntervalMs?, feeSatPerVb?, feePolicy?: { targetBlocks?,
/// bitcoinMinSatPerVb?, bitcoinMaxSatPerVb?, liquidMinSatPerVb?,
/// liquidMaxSatPerVb?, maxFeePercent? }, quoteTtlMs?, makerTimeoutMs?,
/// reverseTimeoutHeadroom?: { bitcoinBlocks?, liquidBlocks? }, apiKey? })`.
/// `apiKey` is a partner's public `kld_` key: quotes then carry the partner
/// fee as `fees.partner`, and swaps are attributed to the partner.
#[wasm_bindgen]
pub struct KaleidoSwap {
    inner: Arc<hl::KaleidoSwap>,
}

#[wasm_bindgen]
impl KaleidoSwap {
    #[wasm_bindgen(constructor)]
    pub fn new(options: JsValue) -> Result<KaleidoSwap, JsValue> {
        let store = js_sys::Reflect::get(&options, &JsValue::from_str("store"))
            .map_err(|_| arg_err("options.store is required"))?;
        let signer = js_sys::Reflect::get(&options, &JsValue::from_str("signer"))
            .map_err(|_| arg_err("options.signer is required"))?;
        if !store.is_object() {
            return Err(arg_err(
                "options.store must be an object with get/create/put/list/nextIndex",
            ));
        }
        if !signer.is_object() {
            return Err(arg_err(
                "options.signer must be an object with publicKey/derivePreimage/signSchnorr/musigNonce/musigPartialSign",
            ));
        }
        check_option_keys(
            &options,
            "reverseTimeoutHeadroom",
            &["bitcoinBlocks", "liquidBlocks"],
        )?;
        check_option_keys(
            &options,
            "feePolicy",
            &[
                "targetBlocks",
                "bitcoinMinSatPerVb",
                "bitcoinMaxSatPerVb",
                "liquidMinSatPerVb",
                "liquidMaxSatPerVb",
                "maxFeePercent",
            ],
        )?;
        let parsed: KaleidoSwapJsOptions = from_js(options)?;
        let inner = hl::KaleidoSwap::new(hl::KaleidoSwapOptions {
            network: parse_network(&parsed.network)?,
            store: Arc::new(JsStore(JsHandle(store))),
            signer: Arc::new(JsSigner(JsHandle(signer))),
            maker_url: parsed.maker_url,
            api_key: parsed
                .api_key
                .as_deref()
                .map(ApiKey::parse)
                .transpose()
                .map_err(core_err)?,
            bitcoin_esplora_url: parsed.bitcoin_esplora_url,
            liquid_esplora_url: parsed.liquid_esplora_url,
            poll_interval: parsed
                .poll_interval_ms
                .map(std::time::Duration::from_millis),
            fee_sat_per_vb: parsed.fee_sat_per_vb,
            fee_policy: parsed.fee_policy,
            quote_ttl: parsed.quote_ttl_ms.map(std::time::Duration::from_millis),
            maker_timeout: parsed
                .maker_timeout_ms
                .map(std::time::Duration::from_millis),
            reverse_timeout_headroom: parsed.reverse_timeout_headroom,
        })
        .map_err(hl_err)?;
        Ok(KaleidoSwap {
            inner: Arc::new(inner),
        })
    }

    #[wasm_bindgen(getter)]
    pub fn network(&self) -> String {
        format!("{:?}", self.inner.network()).to_lowercase()
    }

    /// What the maker last answered in `X-Kaleido-Attribution`: `"api_key"`
    /// when it priced or stored the request for `apiKey`'s partner, `"none"`
    /// when it did not recognise the key and answered with the public price.
    #[wasm_bindgen(getter, js_name = lastAttribution)]
    pub fn last_attribution(&self) -> Option<String> {
        self.inner
            .last_attribution()
            .map(|attribution| attribution.as_str().to_string())
    }

    /// `{ kind: "quote", … } | { kind: "refusal", … }`; amounts are bigint.
    pub async fn quote(&self, request: JsValue) -> Result<JsValue, JsValue> {
        let request: hl::QuoteRequest = from_js(request)?;
        to_js(&self.inner.quote(request).await.map_err(hl_err)?)
    }

    pub async fn start(&self, quote: JsValue, options: JsValue) -> Result<Swap, JsValue> {
        let quote: hl::Quote = from_js(quote)?;
        let options: hl::StartOptions = if options.is_undefined() || options.is_null() {
            hl::StartOptions::default()
        } else {
            from_js(options)?
        };
        let swap = self.inner.start(&quote, options).await.map_err(hl_err)?;
        Ok(Swap {
            inner: Arc::new(swap),
        })
    }

    pub async fn swap(&self, id: StringArg) -> Result<Swap, JsValue> {
        let id = str_arg(id, "id")?;
        let swap = self.inner.swap(&id).await.map_err(hl_err)?;
        Ok(Swap {
            inner: Arc::new(swap),
        })
    }

    /// `{ resumed: Swap[], settled, refunded, failed: record[], errors: { id, code, message }[] }`.
    pub async fn resume(&self) -> Result<JsValue, JsValue> {
        let report = self.inner.resume().await.map_err(hl_err)?;
        let out = js_sys::Object::new();
        let resumed = js_sys::Array::new();
        for swap in report.resumed {
            resumed.push(&JsValue::from(Swap {
                inner: Arc::new(swap),
            }));
        }
        let records = |items: Vec<hl::SwapRecord>| -> Result<js_sys::Array, JsValue> {
            let array = js_sys::Array::new();
            for r in &items {
                array.push(&plain_record(r).map_err(internal_err)?);
            }
            Ok(array)
        };
        js_sys::Reflect::set(&out, &"resumed".into(), &resumed).map_err(internal_err_js)?;
        js_sys::Reflect::set(
            &out,
            &"settled".into(),
            &JsValue::from(records(report.settled)?),
        )
        .map_err(internal_err_js)?;
        js_sys::Reflect::set(
            &out,
            &"refunded".into(),
            &JsValue::from(records(report.refunded)?),
        )
        .map_err(internal_err_js)?;
        js_sys::Reflect::set(
            &out,
            &"failed".into(),
            &JsValue::from(records(report.failed)?),
        )
        .map_err(internal_err_js)?;
        let errors = js_sys::Array::new();
        for failure in &report.errors {
            let item = js_sys::Object::new();
            let code = serde_json::to_value(failure.error.code)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            for (key, value) in [
                ("id", failure.id.as_str()),
                ("code", code.as_str()),
                ("message", failure.error.message.as_str()),
            ] {
                js_sys::Reflect::set(&item, &key.into(), &JsValue::from_str(value))
                    .map_err(internal_err_js)?;
            }
            errors.push(&item);
        }
        js_sys::Reflect::set(&out, &"errors".into(), &errors).map_err(internal_err_js)?;
        Ok(out.into())
    }
}

/// A swap in flight. `phase`, `action` and `record` read the handle's last
/// view; `tick`, `watch`, `settled` and `refund` move it.
#[wasm_bindgen]
pub struct Swap {
    inner: Arc<hl::Swap>,
}

#[wasm_bindgen]
impl Swap {
    #[wasm_bindgen(getter)]
    pub fn id(&self) -> String {
        self.inner.id()
    }

    #[wasm_bindgen(getter)]
    pub fn protocol(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.protocol())
    }

    #[wasm_bindgen(getter)]
    pub fn phase(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.phase())
    }

    /// `{ invoice?, fundingAddress?, fundingAmount?, bip21?, zeroConfLimit? }`.
    #[wasm_bindgen(getter)]
    pub fn action(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.action())
    }

    /// The record as the handle last saw it — the same shape the store holds.
    pub fn record(&self) -> Result<JsValue, JsValue> {
        plain_record(&self.inner.record()).map_err(internal_err)
    }

    pub async fn tick(&self) -> Result<JsValue, JsValue> {
        plain_record(&self.inner.tick().await.map_err(hl_err)?).map_err(internal_err)
    }

    pub async fn refund(&self) -> Result<JsValue, JsValue> {
        plain_record(&self.inner.refund().await.map_err(hl_err)?).map_err(internal_err)
    }

    /// Resolves with the record on `settled`; rejects with a coded error on
    /// any other terminal phase. `onPhase(phase)` fires on every change.
    pub async fn watch(&self, on_phase: Option<js_sys::Function>) -> Result<JsValue, JsValue> {
        let listener = on_phase.map(|f| JsHandle(f.into()));
        let record = self
            .inner
            .watch(|phase| {
                if let Some(JsHandle(f)) = &listener {
                    if let Ok(f) = f.clone().dyn_into::<js_sys::Function>() {
                        let _ = f.call1(&JsValue::NULL, &JsValue::from_str(phase.as_str()));
                    }
                }
            })
            .await
            .map_err(hl_err)?;
        plain_record(&record).map_err(internal_err)
    }

    pub async fn settled(&self) -> Result<JsValue, JsValue> {
        plain_record(&self.inner.settled().await.map_err(hl_err)?).map_err(internal_err)
    }
}
