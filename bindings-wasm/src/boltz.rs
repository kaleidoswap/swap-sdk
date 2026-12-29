// ============================================================================
// Boltz swap API client — the taker's query / create / status surface.
//
// Async reqwest + serde DTOs. The create, status and restore DTOs are typed from
// their Rust definitions (`swap_types.ts`); the rest cross as untyped objects.
// The corridor and atomic methods of the client live in their own modules.
// ============================================================================

use crate::convert::*;
use crate::network::{build_chain, parse_network};
use crate::swap::TxParams;
use ::kaleidoswap::boltz::{
    BoltzApiClientV2, BoltzWsApi as CoreBoltzWsApi, BoltzWsConfig, CreateChainRequest,
    CreateChainResponse, CreateReverseRequest, CreateReverseResponse, CreateSubmarineRequest,
    CreateSubmarineResponse, SwapStatus,
};
use ::kaleidoswap::kaleido::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions};
use ::kaleidoswap::network::Chain;
use ::kaleidoswap::swaps::magic_routing;
use ::kaleidoswap::swaps::rgb::{RgbCooperativeRefundRequest, RgbLockConsignment};
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex as TokioMutex};
use wasm_bindgen::prelude::*;

/// Resolve a Boltz asset identifier to its chain and currency before posting a
/// create request, so an unsupported asset cannot leave an orphan server swap.
fn asset_from_boltz(
    s: &str,
    network: &str,
) -> Result<
    (
        ::kaleidoswap::network::Chain,
        ::kaleidoswap::network::Currency,
    ),
    JsValue,
> {
    use ::kaleidoswap::network::{Chain, Currency};

    let net = parse_network(network)?;
    match s {
        "BTC" => Ok((Chain::Bitcoin(net.into()), Currency::Btc)),
        "USDT-RGB" => Ok((Chain::Bitcoin(net.into()), Currency::UsdtRgb)),
        "L-BTC" => Ok((Chain::Liquid(net.into()), Currency::LBtc)),
        "L-USDT" => Ok((Chain::Liquid(net.into()), Currency::LUsdt)),
        // Named rather than falling through: the maker does publish this
        // symbol, so a caller reading the catalogue arrives here with a route
        // it was shown. The refusal has to say where that route actually lives.
        "ARKD" => Err(arg_err(
            "ARKD is bitcoin on Arkade, and this SDK cannot build or verify an \
             Arkade VHTLC through the Boltz-shaped create routes. Use the Intents \
             corridor instead: quoteLightningSend() / quoteLightningReceive() on \
             this client for the quote, and kaleidoswap/arkade to fund or \
             claim the lockup",
        )),
        other => Err(arg_err(format!("unsupported Boltz asset '{other}'"))),
    }
}

/// Require an explicit local contract pin before any RGB create request.
fn rgb_contract_before_create(
    from: ::kaleidoswap::network::Currency,
    to: ::kaleidoswap::network::Currency,
    reverse: bool,
    contract_id: Option<&str>,
) -> Result<Option<&str>, JsValue> {
    use ::kaleidoswap::network::Currency;
    if from != Currency::UsdtRgb && to != Currency::UsdtRgb {
        return Ok(None);
    }
    let expected = if reverse {
        (Currency::Btc, Currency::UsdtRgb)
    } else {
        (Currency::UsdtRgb, Currency::Btc)
    };
    if (from, to) != expected {
        return Err(arg_err("unsupported USDT-RGB swap direction"));
    }
    match contract_id {
        Some(id) if !id.trim().is_empty() => Ok(Some(id)),
        _ => Err(arg_err(
            "USDT-RGB swaps require rgbContractId before creation",
        )),
    }
}

/// `{ makerUrl, apiKey, timeoutSecs? }` for
/// [`BoltzClient::for_kaleido_maker`]. A named struct rather than positional
/// arguments: two adjacent strings is exactly the signature callers
/// transpose.
struct KaleidoMakerOptions {
    maker_url: String,
    api_key: String,
    timeout_secs: Option<u64>,
}

/// The properties [`KaleidoMakerOptions`] reads, for the unknown-key check.
const KALEIDO_MAKER_OPTION_KEYS: [&str; 3] = ["makerUrl", "apiKey", "timeoutSecs"];

impl KaleidoMakerOptions {
    /// Read the options object by hand, without `from_js`.
    ///
    /// `from_js` reports a type mismatch by handing back serde's message, and
    /// serde renders the offending **value** — so
    /// `forKaleidoMaker(process.env.KALEIDOSWAP_API_KEY)`, the exact transposed
    /// call the named-options shape exists to catch, would throw
    /// `invalid type: string "kld_live_…"` and put the partner key
    /// verbatim into whatever caught it. `ApiKey::parse` is careful never to
    /// echo its input; that care is worth nothing if the value can be echoed
    /// before it ever reaches the parser.
    ///
    /// So every error below names a property and never its contents.
    fn from_js_options(options: JsValue) -> Result<Self, JsValue> {
        let shape = "forKaleidoMaker expects an options object \
                     `{ makerUrl, apiKey, timeoutSecs? }`";
        if !options.is_object() || js_sys::Array::is_array(&options) {
            return Err(arg_err(shape));
        }
        let options: js_sys::Object = options.unchecked_into();

        // Unknown properties are rejected rather than ignored. The near misses
        // are `apikey` and `timeout`, and silently ignoring the latter means a
        // client the caller believes is bounded runs with no timeout at all.
        // Property names are the caller's own literals, so naming them is safe.
        let unknown: Vec<String> = js_sys::Object::keys(&options)
            .iter()
            .filter_map(|key| key.as_string())
            .filter(|key| !KALEIDO_MAKER_OPTION_KEYS.contains(&key.as_str()))
            .collect();
        if !unknown.is_empty() {
            return Err(arg_err(format!(
                "unknown option{} {} — {shape}",
                if unknown.len() == 1 { "" } else { "s" },
                unknown.join(", "),
            )));
        }

        Ok(Self {
            maker_url: required_string_option(&options, "makerUrl")?,
            api_key: required_string_option(&options, "apiKey")?,
            timeout_secs: timeout_secs_option(&options)?,
        })
    }
}

/// The global interfaces that only a worker exposes.
///
/// `ServiceWorkerGlobalScope` and `SharedWorkerGlobalScope` both inherit
/// `WorkerGlobalScope`, so the first name alone covers every worker a browser
/// starts; the other two are listed so a runtime that exposes only the
/// specific interface is still caught.
const WORKER_SCOPE_INTERFACES: [&str; 3] = [
    "WorkerGlobalScope",
    "ServiceWorkerGlobalScope",
    "SharedWorkerGlobalScope",
];

/// Whether this looks like a browser: a page, a worker, or an extension.
///
/// Used only to refuse a secret key kind in a browser (`ApiKeyKind::Secret`); every
/// key Platform issues today is public and runs anywhere.
///
/// One wasm artifact serves both Node and the browser, so there is no
/// build-time split to make this decision at. `document` divides a page from
/// Node, but not every browser context has one: an MV3 extension's service
/// worker and any Web Worker run without a `document`, and an extension is
/// exactly the bundle a store reviewer or a user can unpack. So a context
/// also counts as a browser when it exposes a worker scope interface, or when
/// it is an extension (`chrome.runtime.id`, or `browser.runtime.id` in
/// Firefox). Plain Node has none of these.
fn in_browser() -> bool {
    let global: JsValue = js_sys::global().into();
    let has = |name: &str| js_sys::Reflect::has(&global, &JsValue::from_str(name)).unwrap_or(false);
    has("document")
        || WORKER_SCOPE_INTERFACES.into_iter().any(has)
        || ["chrome", "browser"]
            .into_iter()
            .any(|namespace| extension_runtime_id(&global, namespace).is_truthy())
}

/// `globalThis[namespace].runtime.id`, or `undefined` anywhere along the way.
///
/// A web page in Chrome can have `chrome` and even `chrome.runtime` (for an
/// extension that lists the page as externally connectable), but only an
/// extension's own contexts have an `id` there.
fn extension_runtime_id(global: &JsValue, namespace: &str) -> JsValue {
    ["runtime", "id"]
        .into_iter()
        .fold(property(global, namespace), |value, name| {
            property(&value, name)
        })
}

/// `target[name]`, or `undefined` when `target` is not an object or the read
/// throws.
fn property(target: &JsValue, name: &str) -> JsValue {
    if !target.is_object() {
        return JsValue::UNDEFINED;
    }
    js_sys::Reflect::get(target, &JsValue::from_str(name)).unwrap_or(JsValue::UNDEFINED)
}

/// A required string property, named but never quoted back.
fn required_string_option(options: &js_sys::Object, name: &str) -> Result<String, JsValue> {
    let value = js_sys::Reflect::get(options, &JsValue::from_str(name)).map_err(internal_err_js)?;
    if value.is_undefined() || value.is_null() {
        return Err(arg_err(format!("option `{name}` is required")));
    }
    value
        .as_string()
        .ok_or_else(|| arg_err(format!("option `{name}` must be a string")))
}

/// The optional `timeoutSecs`, as a whole non-negative number of seconds.
///
/// A `bigint` is accepted alongside a `number`: the rest of this surface takes
/// 64-bit values as `bigint`, and a caller who reaches for one here should not
/// be told their timeout is not a number.
///
/// The upper bound is not decoration. `as` on a float is a *saturating* cast, so
/// without it `timeoutSecs: 1e20` would be accepted as `u64::MAX` — a timeout
/// tokio clamps to a deadline that never arrives, leaving a client the caller
/// believes is bounded running with none at all. That is the failure the
/// unknown-option check above exists to prevent, and a caller who spelled the
/// property right should not hit it. No value this accepts is silently changed:
/// every one below the bound casts exactly.
fn timeout_secs_option(options: &js_sys::Object) -> Result<Option<u64>, JsValue> {
    let value = js_sys::Reflect::get(options, &JsValue::from_str("timeoutSecs"))
        .map_err(internal_err_js)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    if let Some(seconds) = value.as_f64() {
        // `u64::MAX as f64` rounds *up* to 2^64, so the comparison has to be
        // strict: every f64 strictly below it is within u64 and casts exactly.
        if seconds.is_finite()
            && seconds >= 0.0
            && seconds.fract() == 0.0
            && seconds < u64::MAX as f64
        {
            return Ok(Some(seconds as u64));
        }
    } else if let Some(seconds) = value.dyn_ref::<js_sys::BigInt>() {
        // `try_from` already refuses anything outside u64, so a `bigint` is
        // never truncated either.
        if let Ok(seconds) = u64::try_from(seconds.clone()) {
            return Ok(Some(seconds));
        }
    }
    Err(arg_err(
        "option `timeoutSecs` must be a whole number of seconds, not negative, \
         and within 64 bits",
    ))
}

/// Async client for the Boltz swap API.
#[wasm_bindgen]
pub struct BoltzClient {
    pub(crate) inner: BoltzApiClientV2,
}

#[wasm_bindgen]
impl BoltzClient {
    /// `new BoltzClient(baseUrl, timeoutSecs?)`. `baseUrl` must use HTTPS,
    /// except for loopback HTTP development endpoints.
    #[wasm_bindgen(constructor)]
    pub fn new(base_url: StringArg, timeout_secs: Option<u64>) -> Result<BoltzClient, JsValue> {
        Ok(BoltzClient {
            inner: BoltzApiClientV2::new(
                str_arg(base_url, "baseUrl")?,
                timeout_secs.map(std::time::Duration::from_secs),
            )
            .map_err(core_err)?,
        })
    }

    /// Client pointed at the default **KaleidoSwap maker** for a network
    /// ("signet" | "regtest").
    ///
    /// "signet" is the KaleidoSwap maker and settles on Mutinynet — pair it with
    /// signet chain access, not testnet3. Rejects "testnet" (we run no testnet3
    /// maker — signet is our testing network) and "mainnet" (no mainnet maker is
    /// live yet) instead of falling back to a third party; to reach any other
    /// maker, pass an explicit base URL to the constructor.
    #[wasm_bindgen(js_name = forNetwork)]
    pub fn for_network(network: StringArg) -> Result<BoltzClient, JsValue> {
        let network = str_arg(network, "network")?;
        Ok(BoltzClient {
            inner: BoltzApiClientV2::default(parse_network(&network)?).map_err(core_err)?,
        })
    }

    /// `BoltzClient.forKaleidoMaker({ makerUrl, apiKey, timeoutSecs? })` — a
    /// client that sends a partner's `kld_` key, so the swaps it creates are
    /// attributed to the partner and priced with the partner's fee.
    ///
    /// `apiKey` is the partner's key from the partner panel, a `kld_test_…` or
    /// `kld_live_…` value. It is a public partner identifier: ship it in the
    /// bundle as a build constant. It works in a page, a Web, shared or service
    /// worker, a browser extension, React Native and Node alike. It attributes
    /// swaps and carries the partner's fee, and never gives a lower price or
    /// higher limits, so a copy of it gains nobody anything. It authorizes no
    /// claim, no refund, no fund movement and no panel access; the per-swap
    /// `swapAuth` credential the maker returns on create stays separate.
    ///
    /// The key goes out on every request to `makerUrl` — the pair cards as well
    /// as the creates, so amounts and the `pairHash` come from the partner's own
    /// card, whose `fees.percentage` includes the partner fee and whose
    /// `fees.partnerPercentage` is that fee — and never anywhere else: not to
    /// Esplora, not to a second maker. `makerUrl` must be `https` unless it is a
    /// loopback address, because over plain HTTP anything on the path could
    /// strip or replace the key. A value that cannot be a key is rejected here.
    ///
    /// A key the maker does not recognise (unknown, revoked or for the other
    /// environment) is not an error: the maker answers with the public price,
    /// unattributed. Read `lastAttribution` to notice it. In a browser the
    /// maker's edge must expose `X-Kaleido-Attribution` for it to be readable.
    ///
    /// A future secret, server-only key kind would be refused in a browser.
    ///
    /// Redirects are declined here as on the server: the core issues every
    /// maker `fetch` with `redirect: "error"`, so a `3xx` away from the maker
    /// fails the request without being followed and no header reaches the
    /// host it named.
    #[wasm_bindgen(js_name = forKaleidoMaker)]
    pub fn for_kaleido_maker(options: JsValue) -> Result<BoltzClient, JsValue> {
        let options = KaleidoMakerOptions::from_js_options(options)?;
        let api_key = ApiKey::parse(&options.api_key).map_err(core_err)?;
        // Every key Platform issues today is public and meant to ship in a
        // bundle, so this never fires for one. It stays for a secret,
        // server-only key kind: that one must not end up where every visitor
        // can read it.
        if api_key.kind().requires_server() && in_browser() {
            return Err(arg_err(
                "refusing to build a client with a secret partner key in a \
                 browser (a page, a worker or an extension): a key in a browser \
                 bundle is visible to anyone who loads or unpacks it. Call this \
                 from Node with the key in server-side configuration.",
            ));
        }
        let client = KaleidoMakerClient::new(KaleidoMakerClientOptions {
            maker_url: options.maker_url,
            api_key,
            timeout: options.timeout_secs.map(std::time::Duration::from_secs),
        })
        .map_err(core_err)?;
        Ok(BoltzClient {
            inner: client.into_inner(),
        })
    }

    /// The environment the configured partner key is scoped to — `"test"`
    /// or `"live"` — or `undefined` for an unauthenticated client.
    ///
    /// Worth asserting at start-up: a `kld_test_…` key against a production
    /// maker is refused by the maker, and this says so before any swap is
    /// attempted.
    #[wasm_bindgen(getter, js_name = apiKeyEnvironment)]
    pub fn api_key_environment(&self) -> Option<String> {
        self.inner
            .api_key()
            .map(|key| key.environment().to_string())
    }

    /// The configured partner key's public identifier — the same one the
    /// partner panel shows. Safe to log; the secret half is not reachable from
    /// JS at all.
    #[wasm_bindgen(getter, js_name = apiKeyId)]
    pub fn api_key_id(&self) -> Option<String> {
        self.inner.api_key().map(|key| key.key_id().to_string())
    }

    /// What the maker last answered in `X-Kaleido-Attribution`, on a pair card
    /// or a create: `"api_key"` when it priced or stored the request for this
    /// client's partner key, `"none"` when it did not recognise the key
    /// (unknown, revoked or for the other environment) and answered with the
    /// public price, unattributed. `undefined` until a response carried it,
    /// which in a browser needs the maker's edge to expose the header.
    #[wasm_bindgen(getter, js_name = lastAttribution)]
    pub fn last_attribution(&self) -> Option<String> {
        self.inner
            .last_attribution()
            .map(|attribution| attribution.as_str().to_string())
    }

    // ---- Rates / limits ----------------------------------------------------

    #[wasm_bindgen(js_name = feeEstimation)]
    pub async fn fee_estimation(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.get_fee_estimation().await.map_err(core_err)?)
    }
    pub async fn height(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.get_height().await.map_err(core_err)?)
    }
    #[wasm_bindgen(js_name = submarinePairs)]
    pub async fn submarine_pairs(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.get_submarine_pairs().await.map_err(core_err)?)
    }
    #[wasm_bindgen(js_name = reversePairs)]
    pub async fn reverse_pairs(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.get_reverse_pairs().await.map_err(core_err)?)
    }
    #[wasm_bindgen(js_name = chainPairs)]
    pub async fn chain_pairs(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.get_chain_pairs().await.map_err(core_err)?)
    }

    // ---- Create swaps ------------------------------------------------------

    // `network` ("mainnet" | "testnet" | "regtest") is used to validate the
    // returned lockup address/tree against the request before the caller funds
    // it — mirroring the checks the native bindings run.
    //
    // `lusdtAssetId` pins the L-USDT asset locally, like `rgbContractId` pins
    // the RGB contract: it is never sent to the maker. Liquid mainnet defaults
    // to the canonical USDt and refuses any other value; testnet and regtest
    // require it. The pair card is only cross-checked against it.

    #[wasm_bindgen(js_name = createSubmarineSwap)]
    pub async fn create_submarine_swap(
        &self,
        network: StringArg,
        req: CreateSubmarineRequestJs,
        rgb_contract_id: Option<StringArg>,
        rgb_max_htlc_sat: Option<BigIntArg>,
        lusdt_asset_id: Option<StringArg>,
    ) -> Result<CreateSubmarineResponseJs, JsValue> {
        let network = str_arg(network, "network")?;
        let rgb_contract_id = opt_str_arg(rgb_contract_id, "rgbContractId")?;
        let rgb_max_htlc_sat = opt_u64_arg(rgb_max_htlc_sat, "rgbMaxHtlcSat")?;
        let lusdt_asset_id = opt_str_arg(lusdt_asset_id, "lusdtAssetId")?;
        let req: CreateSubmarineRequest = from_js(req.into())?;
        let (from_chain, from_currency) = asset_from_boltz(&req.from, &network)?;
        let (to_chain, to_currency) = asset_from_boltz(&req.to, &network)?;
        let rgb_contract_id = rgb_contract_before_create(
            from_currency,
            to_currency,
            false,
            rgb_contract_id.as_deref(),
        )?;
        // Resolve the complete card the caller previously fetched before any
        // maker I/O. The opaque pairHash alone cannot recreate those terms.
        let accepted_pair = self
            .inner
            .retained_submarine_pair(&req.from, &req.to, req.pair_hash.as_deref())
            .map_err(core_err)?;
        // The local asset pin resolves before any I/O, so a missing one never creates a
        // swap; the maker's pair card is then only cross-checked against it.
        let expected_asset_context =
            match ::kaleidoswap::LiquidAssetContext::trusted_lusdt_for_swap(
                from_chain,
                to_chain,
                from_currency,
                to_currency,
                lusdt_asset_id.as_deref(),
            )
            .map_err(core_err)?
            {
                Some(trusted) => {
                    let pair_card = self
                        .inner
                        .get_submarine_pair_asset_context(from_currency, to_currency)
                        .await
                        .map_err(core_err)?;
                    Some(trusted.cross_check_pair_card(pair_card).map_err(core_err)?)
                }
                None => None,
            };
        let resp = self.inner.post_swap_req(&req).await.map_err(core_err)?;
        if let Some(contract_id) = rgb_contract_id {
            let Chain::Bitcoin(chain) = from_chain else {
                unreachable!("RGB is Bitcoin only")
            };
            resp.validate_rgb_with_max_htlc_sat(
                &req.invoice,
                &req.refund_public_key,
                chain,
                contract_id,
                rgb_max_htlc_sat
                    .unwrap_or(::kaleidoswap::swaps::rgb::DEFAULT_MAX_SUBMARINE_HTLC_SAT),
            )
            .map_err(core_err)?;
        } else {
            resp.validate_with_currency_and_asset_context(
                &req.invoice,
                &req.refund_public_key,
                from_chain,
                Some(from_currency),
                expected_asset_context,
            )
            .map_err(core_err)?;
        }
        resp.validate_amounts(&req.invoice, accepted_pair.as_ref())
            .map_err(core_err)?;
        to_typed_js(&resp)
    }
    #[wasm_bindgen(js_name = createReverseSwap)]
    pub async fn create_reverse_swap(
        &self,
        network: StringArg,
        req: CreateReverseRequestJs,
        rgb_contract_id: Option<StringArg>,
        lusdt_asset_id: Option<StringArg>,
    ) -> Result<CreateReverseResponseJs, JsValue> {
        let network = str_arg(network, "network")?;
        let rgb_contract_id = opt_str_arg(rgb_contract_id, "rgbContractId")?;
        let lusdt_asset_id = opt_str_arg(lusdt_asset_id, "lusdtAssetId")?;
        let req: CreateReverseRequest = from_js(req.into())?;
        if req.onchain_amount.is_some() && req.pair_hash.is_none() {
            return Err(arg_err(
                "onchainAmount needs pairHash: the accepted card bounds the invoice",
            ));
        }
        let claim_pk = req.claim_public_key;
        let to = req.to.clone();
        let preimage_hash = req.preimage_hash;
        let invoice = req.invoice.clone();
        let (from_chain, from_currency) = asset_from_boltz(&req.from, &network)?;
        let (to_chain, to_currency) = asset_from_boltz(&to, &network)?;
        let rgb_contract_id = rgb_contract_before_create(
            from_currency,
            to_currency,
            true,
            rgb_contract_id.as_deref(),
        )?;
        // Resolve the complete card the caller previously fetched before any
        // maker I/O. The opaque pairHash alone cannot recreate those terms.
        let accepted_pair = self
            .inner
            .retained_reverse_pair(&req.from, &req.to, req.pair_hash.as_deref())
            .map_err(core_err)?;
        // The local asset pin resolves before any I/O, so a missing one never creates a
        // swap; the maker's pair card is then only cross-checked against it.
        let expected_asset_context =
            match ::kaleidoswap::LiquidAssetContext::trusted_lusdt_for_swap(
                from_chain,
                to_chain,
                from_currency,
                to_currency,
                lusdt_asset_id.as_deref(),
            )
            .map_err(core_err)?
            {
                Some(trusted) => {
                    let pair_card = self
                        .inner
                        .get_reverse_pair_asset_context(from_currency, to_currency)
                        .await
                        .map_err(core_err)?;
                    Some(trusted.cross_check_pair_card(pair_card).map_err(core_err)?)
                }
                None => None,
            };
        // Validate the returned tree/address regardless of request form: derive
        // the payment hash from `preimage_hash` or, in the invoice form, from the
        // invoice itself. Never hand back an unvalidated response to fund.
        let preimage = if let Some(hash) = preimage_hash {
            ::kaleidoswap::util::secrets::Preimage::from_sha256_str(&hash.to_string())
                .map_err(core_err)?
        } else if let Some(inv) = &invoice {
            ::kaleidoswap::util::secrets::Preimage::from_invoice_str(inv).map_err(core_err)?
        } else {
            return Err(arg_err(
                "reverse swap request needs preimageHash or invoice",
            ));
        };
        let resp = self
            .inner
            .post_reverse_req(req.clone())
            .await
            .map_err(core_err)?;
        if let Some(contract_id) = rgb_contract_id {
            let Chain::Bitcoin(chain) = to_chain else {
                unreachable!("RGB is Bitcoin only")
            };
            resp.validate_rgb(&preimage, &claim_pk, chain, contract_id)
                .map_err(core_err)?;
        } else {
            resp.validate_with_source_and_asset_context(
                &preimage,
                &claim_pk,
                from_chain,
                to_chain,
                Some(to_currency),
                expected_asset_context,
            )
            .map_err(core_err)?;
        }
        resp.validate_amounts(&req, accepted_pair.as_ref())
            .map_err(core_err)?;
        to_typed_js(&resp)
    }
    #[wasm_bindgen(js_name = createChainSwap)]
    pub async fn create_chain_swap(
        &self,
        network: StringArg,
        req: CreateChainRequestJs,
        lusdt_asset_id: Option<StringArg>,
    ) -> Result<CreateChainResponseJs, JsValue> {
        let network = str_arg(network, "network")?;
        let lusdt_asset_id = opt_str_arg(lusdt_asset_id, "lusdtAssetId")?;
        let req: CreateChainRequest = from_js(req.into())?;
        // Both keys are required so the returned lockup script/tree can be
        // checked against the request — never hand back an unvalidated
        // response to fund (same guarantee as the reverse path). Reject (and
        // resolve the chains) *before* posting, so a bad request can't create
        // an orphan swap server-side.
        let (claim_pk, refund_pk) = match (req.claim_public_key, req.refund_public_key) {
            (Some(claim_pk), Some(refund_pk)) => (claim_pk, refund_pk),
            _ => {
                return Err(arg_err(
                    "chain swap request needs claimPublicKey and refundPublicKey",
                ))
            }
        };
        let (from_chain, from_currency) = asset_from_boltz(&req.from, &network)?;
        let (to_chain, to_currency) = asset_from_boltz(&req.to, &network)?;
        if from_currency == ::kaleidoswap::network::Currency::UsdtRgb
            || to_currency == ::kaleidoswap::network::Currency::UsdtRgb
        {
            return Err(arg_err("USDT-RGB chain swaps are unsupported"));
        }
        // Resolve the complete card the caller previously fetched before any
        // maker I/O. The opaque pairHash alone cannot recreate those terms.
        let accepted_pair = self
            .inner
            .retained_chain_pair(&req.from, &req.to, req.pair_hash.as_deref())
            .map_err(core_err)?;
        // The local asset pin resolves before any I/O, so a missing one never creates a
        // swap; the maker's pair card is then only cross-checked against it.
        let expected_asset_context =
            match ::kaleidoswap::LiquidAssetContext::trusted_lusdt_for_swap(
                from_chain,
                to_chain,
                from_currency,
                to_currency,
                lusdt_asset_id.as_deref(),
            )
            .map_err(core_err)?
            {
                Some(trusted) => {
                    let pair_card = self
                        .inner
                        .get_chain_pair_asset_context(from_currency, to_currency)
                        .await
                        .map_err(core_err)?;
                    Some(trusted.cross_check_pair_card(pair_card).map_err(core_err)?)
                }
                None => None,
            };
        let (from_asset_context, to_asset_context) = match (from_currency, to_currency) {
            (::kaleidoswap::network::Currency::LUsdt, _) => (expected_asset_context, None),
            (_, ::kaleidoswap::network::Currency::LUsdt) => (None, expected_asset_context),
            _ => (None, None),
        };
        let preimage_hash = req.preimage_hash;
        let resp = self
            .inner
            .post_chain_req(req.clone())
            .await
            .map_err(core_err)?;
        resp.validate_with_currency_and_asset_context(
            &claim_pk,
            &refund_pk,
            from_chain,
            to_chain,
            &preimage_hash,
            Some(from_currency),
            Some(to_currency),
            from_asset_context,
            to_asset_context,
        )
        .map_err(core_err)?;
        resp.validate_amounts(&req, accepted_pair.as_ref())
            .map_err(core_err)?;
        to_typed_js(&resp)
    }

    // ---- Status / lookups --------------------------------------------------

    #[wasm_bindgen(js_name = submarineTx)]
    pub async fn submarine_tx(&self, id: StringArg) -> Result<JsValue, JsValue> {
        let id = str_arg(id, "id")?;
        to_js(&self.inner.get_submarine_tx(&id).await.map_err(core_err)?)
    }
    #[wasm_bindgen(js_name = reverseTx)]
    pub async fn reverse_tx(&self, id: StringArg) -> Result<JsValue, JsValue> {
        let id = str_arg(id, "id")?;
        to_js(&self.inner.get_reverse_tx(&id).await.map_err(core_err)?)
    }
    #[wasm_bindgen(js_name = chainTxs)]
    pub async fn chain_txs(&self, id: StringArg) -> Result<JsValue, JsValue> {
        let id = str_arg(id, "id")?;
        to_js(&self.inner.get_chain_txs(&id).await.map_err(core_err)?)
    }
    #[wasm_bindgen(js_name = submarinePreimage)]
    pub async fn submarine_preimage(&self, id: StringArg) -> Result<JsValue, JsValue> {
        let id = str_arg(id, "id")?;
        to_js(
            &self
                .inner
                .get_submarine_preimage(&id)
                .await
                .map_err(core_err)?,
        )
    }
    /// The maker's raw, **unvalidated** BIP21 for an invoice's magic-routing
    /// hint. Only the address is signed; the amount, scheme and asset are
    /// whatever the maker sent. Pay what `checkMrh` returns instead.
    #[wasm_bindgen(js_name = mrhBip21)]
    pub async fn mrh_bip21(&self, invoice: StringArg) -> Result<JsValue, JsValue> {
        let invoice = str_arg(invoice, "invoice")?;
        to_js(&self.inner.get_mrh_bip21(&invoice).await.map_err(core_err)?)
    }
    /// `checkMrh(invoice, chain, network)` — the validated magic-routing
    /// destination `{ address, amountSat }` for `invoice` on `chain`
    /// (`"bitcoin"` or `"liquid"`) and `network`, or `undefined` when the
    /// invoice carries no hint. Paying `amountSat` to `address` on-chain
    /// settles the invoice and skips the swap entirely.
    ///
    /// Checks the maker's signature over the address, that the BIP21 scheme,
    /// address and asset belong to the chain, and that the amount is positive
    /// and at most the invoice amount (it may be smaller: the maker deducts
    /// its fees). The invoice must carry an amount.
    #[wasm_bindgen(js_name = checkMrh)]
    pub async fn check_mrh(
        &self,
        invoice: StringArg,
        chain: StringArg,
        network: StringArg,
    ) -> Result<JsValue, JsValue> {
        let invoice = str_arg(invoice, "invoice")?;
        let chain = build_chain(&str_arg(chain, "chain")?, &str_arg(network, "network")?)?;
        match magic_routing::check_mrh(&self.inner, &invoice, chain)
            .await
            .map_err(core_err)?
        {
            Some(destination) => to_js(&destination),
            None => Ok(JsValue::UNDEFINED),
        }
    }
    pub async fn swap(&self, swap_id: StringArg) -> Result<GetSwapResponseJs, JsValue> {
        let swap_id = str_arg(swap_id, "swapId")?;
        to_typed_js(&self.inner.get_swap(&swap_id).await.map_err(core_err)?)
    }
    pub async fn quote(&self, swap_id: StringArg) -> Result<JsValue, JsValue> {
        let swap_id = str_arg(swap_id, "swapId")?;
        to_js(&self.inner.get_quote(&swap_id).await.map_err(core_err)?)
    }
    /// `POST /v2/quote` — price one amount on a pair, either side fixed:
    /// `fromAmount` (what you send) or `toAmount` (what you receive). The
    /// answer is checked against the request before it is returned.
    #[wasm_bindgen(js_name = postQuote)]
    pub async fn post_quote(
        &self,
        request: MakerQuoteRequestJs,
    ) -> Result<MakerQuoteResponseJs, JsValue> {
        let request: ::kaleidoswap::boltz::MakerQuoteRequest = from_js(request.into())?;
        to_typed_js(&self.inner.post_quote(&request).await.map_err(core_err)?)
    }
    /// Request an authenticated cooperative signature for a colored RGB refund.
    #[wasm_bindgen(js_name = getRgbRefundPartialSig)]
    pub async fn get_rgb_refund_partial_sig(
        &self,
        swap_id: StringArg,
        request: JsValue,
        swap_auth: StringArg,
    ) -> Result<JsValue, JsValue> {
        let id = str_arg(swap_id, "swapId")?;
        let auth = str_arg(swap_auth, "swapAuth")?;
        let request: RgbCooperativeRefundRequest = from_js(request)?;
        to_js(
            &self
                .inner
                .get_rgb_refund_partial_sig(&id, &request, &auth)
                .await
                .map_err(core_err)?,
        )
    }

    /// Hand the maker a submarine's RGB lock consignment. The taker's rgb-lib
    /// `send` locks with no transport endpoint, so this is how the maker gets
    /// it; post again to replace a consignment rgb-lib refused, until the pay
    /// deadline.
    #[wasm_bindgen(js_name = postSubmarineRgbLock)]
    pub async fn post_submarine_rgb_lock(
        &self,
        swap_id: StringArg,
        lock: RgbLockConsignmentJs,
        swap_auth: StringArg,
    ) -> Result<(), JsValue> {
        let id = str_arg(swap_id, "swapId")?;
        let auth = str_arg(swap_auth, "swapAuth")?;
        let lock: RgbLockConsignment = from_js(lock.into())?;
        self.inner
            .post_submarine_rgb_lock(&id, &lock, &auth)
            .await
            .map_err(core_err)
    }

    /// The maker's RGB lock consignment of a reverse swap, once it has sent
    /// its lock. Accept it with rgb-lib's `accept_htlc_consignment`.
    #[wasm_bindgen(js_name = getReverseRgbLock)]
    pub async fn get_reverse_rgb_lock(
        &self,
        swap_id: StringArg,
        swap_auth: StringArg,
    ) -> Result<RgbLockConsignmentJs, JsValue> {
        let id = str_arg(swap_id, "swapId")?;
        let auth = str_arg(swap_auth, "swapAuth")?;
        to_typed_js(
            &self
                .inner
                .get_reverse_rgb_lock(&id, &auth)
                .await
                .map_err(core_err)?,
        )
    }

    /// Accept a chain-swap re-quote at `amountSat`.
    ///
    /// `swapAuth` is the per-swap credential the KaleidoSwap maker returned as
    /// `swapAuth` on the create response. Accepting commits the maker's payout,
    /// so the maker authorizes it with that credential rather than with the
    /// swap id — which is not a secret. Omit it only for a maker that issues
    /// none (upstream Boltz); against KaleidoSwap the call is rejected with
    /// `401 invalid_swap_auth` and no other route resolves the re-quote, so the
    /// swap runs out its refund path instead.
    ///
    /// Persist `swapAuth` with the swap when you create it. Signed recovery can re-issue
    /// it — `swapRestore` authenticates with an XPUB alone and does not return
    /// it.
    #[wasm_bindgen(js_name = acceptQuote)]
    pub async fn accept_quote(
        &self,
        swap_id: StringArg,
        amount_sat: u64,
        swap_auth: Option<StringArg>,
    ) -> Result<(), JsValue> {
        let swap_id = str_arg(swap_id, "swapId")?;
        let swap_auth = opt_str_arg(swap_auth, "swapAuth")?;
        self.inner
            .accept_quote(&swap_id, amount_sat, swap_auth.as_deref())
            .await
            .map_err(core_err)
    }
    pub async fn nodes(&self) -> Result<JsValue, JsValue> {
        to_js(&self.inner.get_nodes().await.map_err(core_err)?)
    }

    // ---- Recovery ----------------------------------------------------------

    /// Recover a credential by signing with the restored per-swap taker key.
    /// Waits out the maker's rate limit for up to a minute, so several
    /// recoveries in a row take a while.
    #[wasm_bindgen(js_name = recoverSwapAuth)]
    pub async fn recover_swap_auth(
        &self,
        swap_id: StringArg,
        keys_secret_hex: StringArg,
    ) -> Result<String, JsValue> {
        let swap_id = str_arg(swap_id, "swapId")?;
        let secret = str_arg(keys_secret_hex, "keysSecretHex")?;
        let keys = TxParams::keypair_from(&secret, "keysSecretHex")?;
        self.inner
            .recover_swap_auth(&swap_id, &keys)
            .await
            .map_err(core_err)
    }

    /// Discover swaps from an xpub. Pass `"m"` as `derivationPath` when using
    /// `WasmSwapMasterKey.masterXpub()`; the maker's omitted-path default is
    /// intended for a root xpub and will not match this account's child keys.
    #[wasm_bindgen(js_name = swapRestore)]
    pub async fn swap_restore(
        &self,
        xpub: StringArg,
        derivation_path: Option<StringArg>,
        gap_limit: Option<u32>,
    ) -> Result<SwapRestoreResponsesJs, JsValue> {
        let xpub = str_arg(xpub, "xpub")?;
        let derivation_path = opt_str_arg(derivation_path, "derivationPath")?;
        to_typed_js(
            &self
                .inner
                .post_swap_restore(&xpub, derivation_path, gap_limit)
                .await
                .map_err(core_err)?,
        )
    }
    /// Find the highest known key index. Use the same explicit `"m"` path as
    /// `swapRestore` for account xpubs. Results are bounded by the gap limit.
    #[wasm_bindgen(js_name = swapRestoreIndex)]
    pub async fn swap_restore_index(
        &self,
        xpub: StringArg,
        derivation_path: Option<StringArg>,
        gap_limit: Option<u32>,
    ) -> Result<SwapRestoreIndexResponseJs, JsValue> {
        let xpub = str_arg(xpub, "xpub")?;
        let derivation_path = opt_str_arg(derivation_path, "derivationPath")?;
        to_typed_js(
            &self
                .inner
                .post_swap_restore_index(&xpub, derivation_path, gap_limit)
                .await
                .map_err(core_err)?,
        )
    }
}

// ============================================================================
// WebSocket swap-status stream.
//
// JS usage:
//   const ws = new BoltzWsApi(wsUrl);
//   ws.runWsLoop();                       // do NOT await — runs in background
//   const updates = ws.updates();
//   await ws.subscribeSwap(swapId);
//   for (;;) { const status = await updates.next(); ... }
//
// `runWsLoop` is a *sync* method returning a Promise: it clones the inner Arc and
// hands it to future_to_promise, so it does not hold a `&self` borrow across the
// (never-resolving) loop — otherwise wasm-bindgen would reject any other call on
// the same object while the loop is pending.
// ============================================================================

/// Boltz WebSocket status stream.
#[wasm_bindgen]
pub struct BoltzWsApi {
    inner: Arc<CoreBoltzWsApi>,
}

#[wasm_bindgen]
impl BoltzWsApi {
    /// `new BoltzWsApi(wsUrl)` — e.g. `wss://maker.signet.kaleidoswap.com/v2/ws`
    /// (or `wss://api.boltz.exchange/v2/ws` for Boltz).
    #[wasm_bindgen(constructor)]
    pub fn new(ws_url: StringArg) -> Result<BoltzWsApi, JsValue> {
        Ok(BoltzWsApi {
            inner: Arc::new(CoreBoltzWsApi::new(
                str_arg(ws_url, "wsUrl")?,
                BoltzWsConfig::default(),
            )),
        })
    }

    /// Start the reconnecting WS loop in the background. Returns a Promise that
    /// resolves only on shutdown — do NOT await it in normal use.
    #[wasm_bindgen(js_name = runWsLoop)]
    pub fn run_ws_loop(&self) -> js_sys::Promise {
        let inner = self.inner.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            inner.run_ws_loop().await;
            Ok(JsValue::UNDEFINED)
        })
    }

    /// Subscribe to status updates for a swap id.
    #[wasm_bindgen(js_name = subscribeSwap)]
    pub async fn subscribe_swap(&self, swap_id: StringArg) -> Result<(), JsValue> {
        let swap_id = str_arg(swap_id, "swapId")?;
        self.inner.subscribe_swap(&swap_id).await.map_err(core_err)
    }

    /// Whether the loop currently holds a live socket.
    ///
    /// `runWsLoop` reconnects rather than returning, which is what you want
    /// for a long watch — but it means a dropped connection is invisible from
    /// JS: updates simply stop arriving, indistinguishable from a quiet swap.
    /// This is the signal that tells the two apart.
    #[wasm_bindgen(js_name = isConnected)]
    pub async fn is_connected(&self) -> bool {
        self.inner.is_connected().await
    }

    /// Stop `runWsLoop`: close the socket and stop reconnecting. Its promise
    /// then resolves. Freeing the final stream object also stops the loop. A
    /// closed stream stays closed.
    #[wasm_bindgen(js_name = close)]
    pub async fn shutdown(&self) {
        self.inner.shutdown().await
    }

    /// A cursor over swap-status updates (see `BoltzWsUpdates.next`).
    pub fn updates(&self) -> BoltzWsUpdates {
        BoltzWsUpdates {
            inner: TokioMutex::new(self.inner.updates()),
        }
    }
}

/// Cursor over the swap-status broadcast; await `next()` repeatedly.
#[wasm_bindgen]
pub struct BoltzWsUpdates {
    inner: TokioMutex<broadcast::Receiver<SwapStatus>>,
}

#[wasm_bindgen]
impl BoltzWsUpdates {
    /// Resolve with the next `SwapStatus`, or reject if the stream lagged/closed.
    pub async fn next(&self) -> Result<JsValue, JsValue> {
        let mut rx = self.inner.lock().await;
        let status = rx.recv().await.map_err(internal_err)?;
        to_js(&status)
    }
}

/// Refuse to pay a reverse swap whose lockup timeout is mature or within
/// `minHeadroomBlocks` of `currentHeight`. `currentHeight` is the lockup
/// chain's tip from a trusted source (`esploraTipHeight`), never the maker's
/// `height()`.
#[wasm_bindgen(js_name = validateReverseTimeoutHeadroom)]
pub fn validate_reverse_timeout_headroom(
    response: CreateReverseResponseJs,
    current_height: u32,
    min_headroom_blocks: u32,
) -> Result<(), JsValue> {
    let response: CreateReverseResponse = from_js(response.into())?;
    response
        .validate_timeout_headroom(current_height, min_headroom_blocks)
        .map_err(core_err)
}

/// Refuse to fund a submarine swap whose refund timeout has passed at
/// `currentHeight` or, on mainnet, lies more than fourteen days ahead: the
/// lockup is ours again only at that timeout. `chain` is `"bitcoin"` or
/// `"liquid"`; `currentHeight` is that chain's tip from a trusted source.
#[wasm_bindgen(js_name = validateSubmarineRefundTimeout)]
pub fn validate_submarine_refund_timeout(
    response: CreateSubmarineResponseJs,
    network: StringArg,
    chain: StringArg,
    current_height: u32,
) -> Result<(), JsValue> {
    let response: CreateSubmarineResponse = from_js(response.into())?;
    let network = str_arg(network, "network")?;
    let chain = build_chain(&str_arg(chain, "chain")?, &network)?;
    response
        .validate_refund_timeout(chain, current_height)
        .map_err(core_err)
}

/// Refuse to fund a chain swap whose claim leg (`toChain`, the server's lock)
/// is within `minClaimHeadroomBlocks` of its timeout at `toHeight`, or whose
/// lockup leg on `fromChain` does not outlast it or, on mainnet, times out
/// more than fourteen days ahead. `fromChain`/`toChain` are `"bitcoin"` or
/// `"liquid"`; both heights come from trusted chain sources.
#[wasm_bindgen(js_name = validateChainTimeoutHeadroom)]
pub fn validate_chain_timeout_headroom(
    response: CreateChainResponseJs,
    network: StringArg,
    from_chain: StringArg,
    from_height: u32,
    to_chain: StringArg,
    to_height: u32,
    min_claim_headroom_blocks: u32,
) -> Result<(), JsValue> {
    let response: CreateChainResponse = from_js(response.into())?;
    let network = str_arg(network, "network")?;
    let from_chain = build_chain(&str_arg(from_chain, "fromChain")?, &network)?;
    let to_chain = build_chain(&str_arg(to_chain, "toChain")?, &network)?;
    response
        .validate_timeout_headroom(
            from_chain,
            from_height,
            to_chain,
            to_height,
            min_claim_headroom_blocks,
        )
        .map_err(core_err)
}

#[cfg(test)]
mod boltz_asset_tests {
    use super::*;
    use ::kaleidoswap::network::{BitcoinChain, Chain, Currency, LiquidChain};

    /// `ARKD` is a symbol the maker publishes, so a caller reading the
    /// catalogue arrives here holding a route it was shown. The refusal has
    /// to name where that route actually lives, not just that it is refused.
    #[test]
    fn arkd_is_refused_with_a_pointer_to_the_corridor() {
        let err = asset_from_boltz("ARKD", "signet").unwrap_err();
        let message = js_sys::Reflect::get(&err, &JsValue::from_str("message"))
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_default();
        assert!(message.contains("Intents corridor"), "{message}");
        assert!(message.contains("quoteLightningReceive"), "{message}");
        assert!(message.contains("kaleidoswap/arkade"), "{message}");
    }

    #[test]
    fn lusdt_resolves_to_liquid_chain_and_distinct_currency() {
        let (chain, currency) = asset_from_boltz("L-USDT", "regtest").unwrap();

        assert_eq!(chain, Chain::Liquid(LiquidChain::LiquidRegtest));
        assert_eq!(currency, Currency::LUsdt);
    }

    /// `"signet"` must parse (it is the KaleidoSwap maker's network) and fan out
    /// to signet chain access — never testnet3, which encodes addresses
    /// identically and so mismatches without erroring.
    #[test]
    fn signet_resolves_to_signet_chain() {
        let (chain, currency) = asset_from_boltz("BTC", "signet").unwrap();

        assert_eq!(chain, Chain::Bitcoin(BitcoinChain::BitcoinSignet));
        assert_eq!(currency, Currency::Btc);

        // Liquid has no signet, so the L-BTC side pairs with Liquid testnet.
        let (chain, _) = asset_from_boltz("L-BTC", "signet").unwrap();
        assert_eq!(chain, Chain::Liquid(LiquidChain::LiquidTestnet));
    }
}
