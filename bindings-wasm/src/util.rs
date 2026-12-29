use crate::convert::*;
use crate::network::parse_network;
use ::kaleidoswap::util::secrets::{Preimage, SwapMasterKey};
use wasm_bindgen::prelude::*;

// ============================================================================
// Swap key management (client-side crypto). This is the browser entry point for
// deriving per-swap keys and preimages; swap-script/tx construction is exposed
// incrementally on top of these.
// ============================================================================

/// A derived swap key, returned to JS as `{ publicKey, secretKey }` (hex).
#[derive(serde::Serialize)]
struct DerivedKey {
    #[serde(rename = "publicKey")]
    public_key: String,
    #[serde(rename = "secretKey")]
    secret_key: String,
}

/// A derived preimage and its hashes, returned to JS as
/// `{ preimage, sha256, hash160 }` (hex). A named struct rather than an ad-hoc
/// `serde_json::json!` value: `json!`'s object variant is a map, so it reached JS
/// as a `Map` while its neighbour [`DerivedKey`] arrived as a plain object, and
/// `preimage.sha256` read `undefined` against the `DerivedPreimage` interface the
/// TS SDK declares. Nothing about a preimage has dynamic keys.
#[derive(serde::Serialize)]
pub(crate) struct DerivedPreimage {
    pub(crate) preimage: String,
    pub(crate) sha256: String,
    pub(crate) hash160: String,
}

/// Wraps [`SwapMasterKey`] for JS: BIP85-derived swap keys from a wallet mnemonic.
#[wasm_bindgen]
pub struct WasmSwapMasterKey {
    inner: SwapMasterKey,
}

#[wasm_bindgen]
impl WasmSwapMasterKey {
    /// Derive the swap master key from a wallet mnemonic (BIP85 index 26589).
    /// `network` is one of "mainnet" | "testnet" | "regtest".
    #[wasm_bindgen(js_name = fromWalletMnemonic)]
    pub fn from_wallet_mnemonic(
        wallet_mnemonic: StringArg,
        passphrase: Option<StringArg>,
        network: StringArg,
    ) -> Result<WasmSwapMasterKey, JsValue> {
        let wallet_mnemonic = str_arg(wallet_mnemonic, "walletMnemonic")?;
        let passphrase = opt_str_arg(passphrase, "passphrase")?;
        let network = str_arg(network, "network")?;
        let inner = SwapMasterKey::new(
            &wallet_mnemonic,
            passphrase.as_deref(),
            parse_network(&network)?,
        )
        .map_err(core_err)?;
        Ok(WasmSwapMasterKey { inner })
    }

    /// Reconstruct from the swap (rescue) mnemonic directly.
    #[wasm_bindgen(js_name = fromSwapMnemonic)]
    pub fn from_swap_mnemonic(
        mnemonic: StringArg,
        passphrase: Option<StringArg>,
        network: StringArg,
    ) -> Result<WasmSwapMasterKey, JsValue> {
        let mnemonic = str_arg(mnemonic, "mnemonic")?;
        let passphrase = opt_str_arg(passphrase, "passphrase")?;
        let network = str_arg(network, "network")?;
        let inner = SwapMasterKey::from_mnemonic(
            &mnemonic,
            passphrase.as_deref(),
            parse_network(&network)?,
        )
        .map_err(core_err)?;
        Ok(WasmSwapMasterKey { inner })
    }

    /// The BIP85-derived swap (rescue) mnemonic.
    #[wasm_bindgen(js_name = swapMnemonic)]
    pub fn swap_mnemonic(&self) -> String {
        self.inner.mnemonic.to_string()
    }

    /// The master xpub to register with the swap-restore API.
    #[wasm_bindgen(js_name = masterXpub)]
    pub fn master_xpub(&self) -> String {
        self.inner.get_master_xpub().to_string()
    }

    /// Derive the swap keypair at `index`, returned as `{ publicKey, secretKey }`.
    #[wasm_bindgen(js_name = deriveSwapKey)]
    pub fn derive_swap_key(&self, index: u64) -> Result<JsValue, JsValue> {
        let kp = self.inner.derive_swapkey(index).map_err(core_err)?;
        to_js(&DerivedKey {
            public_key: kp.public_key().to_string(),
            secret_key: kp.secret_key().display_secret().to_string(),
        })
    }

    /// Derive the deterministic preimage for the swap at `index`
    /// (`sha256(privateKey)`), returned as `{ preimage, sha256, hash160 }` hex.
    #[wasm_bindgen(js_name = derivePreimage)]
    pub fn derive_preimage(&self, index: u64) -> Result<JsValue, JsValue> {
        let kp = self.inner.derive_swapkey(index).map_err(core_err)?;
        let p = Preimage::from_swap_key(&kp);
        // `Preimage::bytes` is optional in general — a preimage rebuilt from its
        // hash alone has none — but `from_swap_key` always fills it, so this
        // cannot be hit from here. Report it rather than unwrapping: the `json!`
        // value this replaced would have quietly emitted `preimage: null` against
        // a declared `string`, and an error is the honest form of "no preimage".
        let preimage = p
            .to_string()
            .ok_or_else(|| internal_err("derived preimage has no bytes"))?;
        to_js(&DerivedPreimage {
            preimage,
            sha256: p.sha256.to_string(),
            hash160: p.hash160.to_string(),
        })
    }
}
