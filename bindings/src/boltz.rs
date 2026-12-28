use bitcoin::hashes::sha256;
use bitcoin::key::PublicKey;
use bitcoin::secp256k1::PublicKey as Secp256k1PublicKey;
use kaleidoswap::boltz::{
    self, BoltzWsConfig, ChainSwapDetails, CreateChainResponse, CreateReverseResponse, Side,
};
use kaleidoswap::boltz::{
    ChannelInfo, FailureReasonIncorrectAmounts, SubSwapStates, SwapStatus, TransactionInfo,
};
use kaleidoswap::error::Error as CoreError;
use kaleidoswap::kaleido::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions};
use kaleidoswap::network::{Chain, Currency, Network};
use kaleidoswap::swaps::boltz::*;
use kaleidoswap::swaps::magic_routing::{self, MrhDestination};
use kaleidoswap::swaps::{RgbLock, RgbLockConsignment};
use kaleidoswap::util::secrets::Preimage;
use kaleidoswap::LiquidAssetContext;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::broadcast::Receiver;
use tokio::sync::Mutex;
use uniffi::Record;

#[derive(Debug, Error, uniffi::Enum)]
pub enum Error {
    #[error("HTTP error: {0}")]
    Http(String),

    #[error("A caller-provided Liquid policy-asset input is required to pay fees")]
    LiquidFeeAssetRequired,

    #[error("{0}")]
    Generic(String),

    #[error("A caller-provided Bitcoin fee input is required for this RGB spend")]
    RgbFeeInputRequired,

    // Appended, not inserted: variant order is the FFI wire order.
    #[error("{code:?}: {message}")]
    Swap {
        code: kaleidoswap::kaleidoswap::SwapErrorCode,
        message: String,
        swap_id: Option<String>,
    },
}

impl From<CoreError> for Error {
    fn from(err: CoreError) -> Self {
        match err {
            // `message_with_causes`, not `message`: this surface is a string
            // and cannot walk the source chain, and for a request failure the
            // useful half — "connection refused", "dns error" — is a cause
            // below reqwest's own layer.
            CoreError::HTTP(_) => Error::Http(err.message_with_causes()),
            CoreError::LiquidFeeAssetRequired => Error::LiquidFeeAssetRequired,
            CoreError::RgbFeeInputRequired => Error::RgbFeeInputRequired,
            _ => Error::Generic(err.message()),
        }
    }
}

#[derive(Debug, uniffi::Object)]
pub struct SwapClient {
    pub(crate) inner: boltz::BoltzApiClientV2,
}

#[uniffi::remote(Record)]
pub struct BoltzWsConfig {
    pub keep_alive_interval: Duration,
    pub reconnect_delay: Duration,
    pub subscription_timeout: Duration,
    pub protocols: Option<Vec<String>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl SwapClient {
    /// Build a client for an HTTPS maker, or a loopback HTTP development
    /// endpoint.
    #[uniffi::constructor]
    pub fn new(base_url: &str, timeout: Option<u64>) -> Result<Self, Error> {
        Ok(Self {
            inner: boltz::BoltzApiClientV2::new(
                base_url.to_string(),
                timeout.map(Duration::from_secs),
            )?,
        })
    }

    /// Client pointed at the default **KaleidoSwap maker** for `network`.
    ///
    /// `Signet` is the KaleidoSwap maker (settles on Mutinynet — use
    /// `BitcoinSignet` chain access, not testnet3); `Regtest` is the local
    /// harness. Errors on `Testnet` (we run no testnet3 maker — signet is our
    /// testing network) and on `Mainnet` (no mainnet maker yet), rather than
    /// falling back to a third party. To reach any other maker, use `new` with
    /// an explicit `base_url`.
    #[uniffi::constructor]
    pub fn default(network: Network) -> Result<Self, Error> {
        Ok(Self {
            inner: boltz::BoltzApiClientV2::default(network)?,
        })
    }

    /// Client for the **KaleidoSwap maker** that sends a partner's `kld_` key,
    /// so the swaps it creates are attributed to the partner and priced with
    /// the partner's fee.
    ///
    /// `api_key` is the partner's key from the partner panel — a `kld_test_…`
    /// or `kld_live_…` value. It is a public partner identifier: ship it inside
    /// the app or the service as a build constant. It attributes swaps and
    /// carries the partner's fee, and never gives a lower price or higher
    /// limits, so a copy of it gains nobody anything. It authorizes no claim,
    /// no refund, no fund movement and no panel access; the per-swap
    /// `swap_auth` credential the maker returns on create stays separate.
    ///
    /// The key goes out on every request to `maker_url` — the pair cards as
    /// well as the creates, so the amounts and the `pair_hash` a swap is
    /// created with come from the partner's own card, whose `percentage`
    /// includes the partner fee and whose `partner_percentage` is that fee —
    /// and is never sent anywhere else. `maker_url` must be `https` unless it is
    /// a loopback address: over plain HTTP anything on the path could strip or
    /// replace the key. A value that cannot be a key is rejected here.
    ///
    /// A key the maker does not recognise (unknown, revoked or for the other
    /// environment) is not an error: the maker prices and creates at the public
    /// price, unattributed. Read `last_attribution` to notice it.
    #[uniffi::constructor]
    pub fn kaleido_maker(
        maker_url: &str,
        api_key: &str,
        timeout: Option<u64>,
    ) -> Result<Self, Error> {
        Ok(Self {
            inner: KaleidoMakerClient::new(KaleidoMakerClientOptions {
                maker_url: maker_url.to_string(),
                api_key: ApiKey::parse(api_key)?,
                timeout: timeout.map(Duration::from_secs),
            })?
            .into_inner(),
        })
    }

    /// The environment the configured partner key is scoped to — `"test"`
    /// or `"live"` — or `None` for an unauthenticated client.
    ///
    /// Worth asserting at start-up: a `kld_test_…` key against a production
    /// maker is refused by the maker, and this says so before any swap is
    /// attempted.
    #[uniffi::method]
    pub fn api_key_environment(&self) -> Option<String> {
        self.inner
            .api_key()
            .map(|key| key.environment().to_string())
    }

    /// The configured partner key's public identifier — the same one the
    /// partner panel shows. Safe to log and to name in a support request; the
    /// secret half is not reachable from here.
    #[uniffi::method]
    pub fn api_key_id(&self) -> Option<String> {
        self.inner.api_key().map(|key| key.key_id().to_string())
    }

    /// What the maker last answered in `X-Kaleido-Attribution`, on a pair
    /// card or a create: `"api_key"` when it priced or stored the request for
    /// this client's partner key, `"none"` when it did not recognise the key
    /// (unknown, revoked or for the other environment) and answered with the
    /// public price, unattributed. `None` until a response carried it.
    #[uniffi::method]
    pub fn last_attribution(&self) -> Option<String> {
        self.inner
            .last_attribution()
            .map(|attribution| attribution.as_str().to_string())
    }

    #[uniffi::method]
    pub async fn create_swap(
        &self,
        swap_request: CreateSubmarineRequest,
    ) -> Result<CreateSubmarineResponse, Error> {
        let from_currency = swap_request
            .from
            .resolve_currency(swap_request.from_currency)?;
        let to_currency = swap_request.to.resolve_currency(swap_request.to_currency)?;
        let rgb_contract_id = rgb_contract_before_create(
            from_currency,
            to_currency,
            false,
            swap_request.rgb_contract_id.as_deref(),
        )?;
        // Resolve the complete card the caller previously fetched before any
        // maker I/O. The opaque pairHash alone cannot recreate those terms.
        let accepted_pair = self.inner.retained_submarine_pair(
            &from_currency.to_string(),
            &to_currency.to_string(),
            swap_request.pair_hash.as_deref(),
        )?;
        // The local asset pin resolves before any I/O, so a missing one never creates a
        // swap; the maker's pair card is then only cross-checked against it.
        let expected_asset_context = match LiquidAssetContext::trusted_lusdt_for_swap(
            swap_request.from,
            swap_request.to,
            from_currency,
            to_currency,
            swap_request.lusdt_asset_id.as_deref(),
        )? {
            Some(trusted) => {
                let pair_card = self
                    .inner
                    .get_submarine_pair_asset_context(from_currency, to_currency)
                    .await?;
                Some(trusted.cross_check_pair_card(pair_card)?)
            }
            None => None,
        };
        let response = self
            .inner
            .post_swap_req(&boltz::CreateSubmarineRequest {
                from: from_currency.to_string(),
                to: to_currency.to_string(),
                invoice: swap_request.invoice.clone(),
                refund_public_key: swap_request.refund_public_key,
                pair_hash: swap_request.pair_hash.clone(),
                referral_id: swap_request.referral_id.clone(),
                webhook: None,
            })
            .await?;
        if let Some(contract_id) = rgb_contract_id {
            let Chain::Bitcoin(chain) = swap_request.from else {
                unreachable!("USDT-RGB resolves only on Bitcoin")
            };
            response.validate_rgb_with_max_htlc_sat(
                &swap_request.invoice,
                &swap_request.refund_public_key,
                chain,
                contract_id,
                swap_request
                    .rgb_max_htlc_sat
                    .unwrap_or(kaleidoswap::swaps::rgb::DEFAULT_MAX_SUBMARINE_HTLC_SAT),
            )?;
        } else {
            response.validate_with_currency_and_asset_context(
                &swap_request.invoice,
                &swap_request.refund_public_key,
                swap_request.from,
                Some(from_currency),
                expected_asset_context,
            )?;
        }
        response.validate_amounts(&swap_request.invoice, accepted_pair.as_ref())?;
        Ok(response)
    }

    #[uniffi::method]
    pub async fn create_reverse_swap(
        &self,
        swap_request: CreateReverseRequest,
    ) -> Result<CreateReverseResponse, Error> {
        let from_currency = swap_request
            .from
            .resolve_currency(swap_request.from_currency)?;
        let to_currency = swap_request.to.resolve_currency(swap_request.to_currency)?;
        let rgb_contract_id = rgb_contract_before_create(
            from_currency,
            to_currency,
            true,
            swap_request.rgb_contract_id.as_deref(),
        )?;
        // Resolve the complete card the caller previously fetched before any
        // maker I/O. The opaque pairHash alone cannot recreate those terms.
        let accepted_pair = self.inner.retained_reverse_pair(
            &from_currency.to_string(),
            &to_currency.to_string(),
            swap_request.pair_hash.as_deref(),
        )?;
        // The local asset pin resolves before any I/O, so a missing one never creates a
        // swap; the maker's pair card is then only cross-checked against it.
        let expected_asset_context = match LiquidAssetContext::trusted_lusdt_for_swap(
            swap_request.from,
            swap_request.to,
            from_currency,
            to_currency,
            swap_request.lusdt_asset_id.as_deref(),
        )? {
            Some(trusted) => {
                let pair_card = self
                    .inner
                    .get_reverse_pair_asset_context(from_currency, to_currency)
                    .await?;
                Some(trusted.cross_check_pair_card(pair_card)?)
            }
            None => None,
        };
        if swap_request.invoice_amount.is_some() == swap_request.onchain_amount.is_some() {
            return Err(Error::Generic(
                "set exactly one of invoice_amount and onchain_amount".to_string(),
            ));
        }
        if swap_request.onchain_amount.is_some() && swap_request.pair_hash.is_none() {
            return Err(Error::Generic(
                "onchain_amount needs pair_hash: the accepted card bounds the invoice".to_string(),
            ));
        }
        let request = boltz::CreateReverseRequest {
            invoice_amount: swap_request.invoice_amount,
            onchain_amount: swap_request.onchain_amount,
            invoice: None,
            from: from_currency.to_string(),
            to: to_currency.to_string(),
            preimage_hash: Some(
                swap_request
                    .preimage_hash
                    .parse::<sha256::Hash>()
                    .map_err(|e| Error::Generic(e.to_string()))?,
            ),
            claim_public_key: swap_request.claim_public_key,
            pair_hash: swap_request.pair_hash,
            description: swap_request.description,
            description_hash: swap_request.description_hash,
            address: swap_request.address,
            address_signature: swap_request.address_signature,
            referral_id: swap_request.referral_id,
            webhook: None,
            claim_fee_output: None,
        };
        let response = self.inner.post_reverse_req(request.clone()).await?;
        if let Some(contract_id) = rgb_contract_id {
            let Chain::Bitcoin(chain) = swap_request.to else {
                unreachable!("USDT-RGB resolves only on Bitcoin")
            };
            response.validate_rgb(
                &Preimage::from_sha256_str(&swap_request.preimage_hash)?,
                &swap_request.claim_public_key,
                chain,
                contract_id,
            )?;
        } else {
            response.validate_with_source_and_asset_context(
                &Preimage::from_sha256_str(&swap_request.preimage_hash)?,
                &swap_request.claim_public_key,
                swap_request.from,
                swap_request.to,
                Some(to_currency),
                expected_asset_context,
            )?;
        }
        response.validate_amounts(&request, accepted_pair.as_ref())?;
        Ok(response)
    }

    #[uniffi::method]
    pub async fn create_chain_swap(
        &self,
        swap_request: CreateChainRequest,
    ) -> Result<CreateChainResponse, Error> {
        let from_currency = swap_request
            .from
            .resolve_currency(swap_request.from_currency)?;
        let to_currency = swap_request.to.resolve_currency(swap_request.to_currency)?;
        if from_currency == Currency::UsdtRgb || to_currency == Currency::UsdtRgb {
            return Err(Error::Generic(
                "USDT-RGB chain swaps are unsupported".into(),
            ));
        }
        // Resolve the complete card the caller previously fetched before any
        // maker I/O. The opaque pairHash alone cannot recreate those terms.
        let accepted_pair = self.inner.retained_chain_pair(
            &from_currency.to_string(),
            &to_currency.to_string(),
            swap_request.pair_hash.as_deref(),
        )?;
        // The local asset pin resolves before any I/O, so a missing one never creates a
        // swap; the maker's pair card is then only cross-checked against it.
        let expected_asset_context = match LiquidAssetContext::trusted_lusdt_for_swap(
            swap_request.from,
            swap_request.to,
            from_currency,
            to_currency,
            swap_request.lusdt_asset_id.as_deref(),
        )? {
            Some(trusted) => {
                let pair_card = self
                    .inner
                    .get_chain_pair_asset_context(from_currency, to_currency)
                    .await?;
                Some(trusted.cross_check_pair_card(pair_card)?)
            }
            None => None,
        };
        let (from_asset_context, to_asset_context): (
            Option<LiquidAssetContext>,
            Option<LiquidAssetContext>,
        ) = match (from_currency, to_currency) {
            (Currency::LUsdt, _) => (expected_asset_context, None),
            (_, Currency::LUsdt) => (None, expected_asset_context),
            _ => (None, None),
        };
        let preimage_hash = swap_request
            .preimage_hash
            .parse::<sha256::Hash>()
            .map_err(|e| Error::Generic(e.to_string()))?;
        let request = boltz::CreateChainRequest {
            from: from_currency.to_string(),
            to: to_currency.to_string(),
            preimage_hash,
            claim_public_key: Some(swap_request.claim_public_key),
            refund_public_key: Some(swap_request.refund_public_key),
            user_lock_amount: swap_request.user_lock_amount,
            server_lock_amount: swap_request.server_lock_amount,
            pair_hash: swap_request.pair_hash,
            referral_id: swap_request.referral_id,
            webhook: None,
            claim_fee_output: None,
        };
        let response = self.inner.post_chain_req(request.clone()).await?;
        response.validate_with_currency_and_asset_context(
            &swap_request.claim_public_key,
            &swap_request.refund_public_key,
            swap_request.from,
            swap_request.to,
            &preimage_hash,
            Some(from_currency),
            Some(to_currency),
            from_asset_context,
            to_asset_context,
        )?;
        response.validate_amounts(&request, accepted_pair.as_ref())?;
        Ok(response)
    }

    #[uniffi::method]
    pub async fn get_submarine_pairs(&self) -> Result<GetSubmarinePairsResponse, Error> {
        let response = self.inner.get_submarine_pairs().await?;
        Ok(response)
    }

    #[uniffi::method]
    pub async fn get_reverse_pairs(&self) -> Result<GetReversePairsResponse, Error> {
        let response = self.inner.get_reverse_pairs().await?;
        Ok(response)
    }

    #[uniffi::method]
    pub async fn get_chain_pairs(&self) -> Result<GetChainPairsResponse, Error> {
        let response = self.inner.get_chain_pairs().await?;
        Ok(response)
    }

    #[uniffi::method]
    pub async fn get_height(&self) -> Result<HeightResponse, Error> {
        Ok(self.inner.get_height().await?)
    }

    #[uniffi::method]
    pub async fn get_fee_estimation(&self) -> Result<GetFeeEstimationResponse, Error> {
        Ok(self.inner.get_fee_estimation().await?)
    }

    /// The maker's raw, **unvalidated** BIP21 for an invoice's magic-routing
    /// hint. Only the address is signed; the amount, scheme and asset are
    /// whatever the maker sent. Pay what [`Self::check_mrh`] returns instead.
    #[uniffi::method]
    pub async fn get_mrh_bip21(&self, invoice: &str) -> Result<MrhResponse, Error> {
        Ok(self.inner.get_mrh_bip21(invoice).await?)
    }

    /// The validated magic-routing destination for `invoice` on `chain`, or
    /// `None` when the invoice carries no hint. Paying `amount_sat` to
    /// `address` on-chain settles the invoice and skips the swap entirely.
    ///
    /// Checks the maker's signature over the address, that the BIP21 scheme,
    /// address and asset belong to `chain`, and that the amount is positive
    /// and at most the invoice amount (it may be smaller: the maker deducts
    /// its fees). The invoice must carry an amount.
    #[uniffi::method]
    pub async fn check_mrh(
        &self,
        invoice: &str,
        chain: Chain,
    ) -> Result<Option<MrhDestination>, Error> {
        Ok(magic_routing::check_mrh(&self.inner, invoice, chain).await?)
    }

    #[uniffi::method]
    pub async fn get_submarine_tx(&self, id: &str) -> Result<SubmarineSwapTxResp, Error> {
        Ok(self.inner.get_submarine_tx(id).await?)
    }

    #[uniffi::method]
    pub async fn get_submarine_preimage(
        &self,
        id: &str,
    ) -> Result<SubmarineSwapPreimageResp, Error> {
        Ok(self.inner.get_submarine_preimage(id).await?)
    }

    #[uniffi::method]
    pub async fn get_reverse_tx(&self, id: &str) -> Result<ReverseSwapTxResp, Error> {
        Ok(self.inner.get_reverse_tx(id).await?)
    }

    #[uniffi::method]
    pub async fn get_chain_txs(&self, id: &str) -> Result<ChainSwapTxResp, Error> {
        Ok(self.inner.get_chain_txs(id).await?)
    }

    /// The swap's current state, and — against the KaleidoSwap maker — its
    /// event history and failure detail.
    #[uniffi::method]
    pub async fn get_swap(&self, swap_id: &str) -> Result<GetSwapResponse, Error> {
        Ok(self.inner.get_swap(swap_id).await?)
    }

    /// Price one amount on the KaleidoSwap maker's `POST /v2/quote`, either
    /// side fixed: build the request with `from_amount` (what you send) or
    /// `to_amount` (what you receive). The answer is checked against the
    /// request before it is returned.
    #[uniffi::method]
    pub async fn post_quote(
        &self,
        request: MakerQuoteRequest,
    ) -> Result<MakerQuoteResponse, Error> {
        Ok(self.inner.post_quote(&request).await?)
    }

    /// The re-quoted server lockup amount for a chain swap whose user lockup
    /// arrived for a different amount than agreed.
    #[uniffi::method]
    pub async fn get_quote(&self, swap_id: &str) -> Result<GetQuoteResponse, Error> {
        Ok(self.inner.get_quote(swap_id).await?)
    }

    /// Accept a chain-swap re-quote at `amount_sat`.
    ///
    /// `swap_auth` is the per-swap credential the KaleidoSwap maker returned
    /// as `swapAuth` on the create response. Accepting commits the maker's
    /// payout, so the maker authorizes it with that credential rather than
    /// with the swap id — which is not a secret. Omit it only for a maker that
    /// issues none (upstream Boltz); against KaleidoSwap the call is rejected
    /// with `401 invalid_swap_auth` and no other route resolves the re-quote,
    /// so the swap runs out its refund path instead.
    ///
    /// Persist `swap_auth` with the swap when you create it. Signed recovery can re-issue
    /// it — [`Self::swap_restore`] authenticates with an XPUB alone and does
    /// not return it.
    #[uniffi::method]
    pub async fn accept_quote(
        &self,
        swap_id: &str,
        amount_sat: u64,
        swap_auth: Option<String>,
    ) -> Result<(), Error> {
        Ok(self
            .inner
            .accept_quote(swap_id, amount_sat, swap_auth.as_deref())
            .await?)
    }

    #[uniffi::method]
    pub async fn get_rgb_refund_partial_sig(
        &self,
        swap_id: &str,
        request: kaleidoswap::swaps::rgb::RgbCooperativeRefundRequest,
        swap_auth: &str,
    ) -> Result<kaleidoswap::swaps::rgb::RgbCooperativeRefundResponse, Error> {
        Ok(self
            .inner
            .get_rgb_refund_partial_sig(swap_id, &request, swap_auth)
            .await?)
    }

    /// Hand the maker a submarine's RGB lock consignment. The taker's rgb-lib
    /// `send` locks with no transport endpoint, so this is how the maker gets
    /// it; post again to replace a consignment rgb-lib refused, until the pay
    /// deadline.
    #[uniffi::method]
    pub async fn post_submarine_rgb_lock(
        &self,
        swap_id: &str,
        lock: RgbLockConsignment,
        swap_auth: &str,
    ) -> Result<(), Error> {
        Ok(self
            .inner
            .post_submarine_rgb_lock(swap_id, &lock, swap_auth)
            .await?)
    }

    /// The maker's RGB lock consignment of a reverse swap, once it has sent
    /// its lock. Accept it with rgb-lib's `accept_htlc_consignment`.
    #[uniffi::method]
    pub async fn get_reverse_rgb_lock(
        &self,
        swap_id: &str,
        swap_auth: &str,
    ) -> Result<RgbLockConsignment, Error> {
        Ok(self.inner.get_reverse_rgb_lock(swap_id, swap_auth).await?)
    }

    /// The maker's Lightning nodes, keyed by implementation (`LND`, `CLN`).
    #[uniffi::method]
    pub async fn get_nodes(&self) -> Result<GetNodesResponse, Error> {
        Ok(self.inner.get_nodes().await?)
    }

    /// Recover a swap credential using the wallet's restored taker key.
    /// Waits out the maker's rate limit for up to a minute, so several
    /// recoveries in a row take a while.
    #[uniffi::method]
    pub async fn recover_swap_auth(
        &self,
        swap_id: String,
        keys: Arc<crate::swap::KeyPair>,
    ) -> Result<String, Error> {
        Ok(self.inner.recover_swap_auth(&swap_id, &keys.inner).await?)
    }

    /// Every swap the maker has seen for `xpub` — the recovery entry point
    /// after a reinstall, and what a mobile client calls on launch to find
    /// swaps it still owes a claim or a refund.
    #[uniffi::method]
    pub async fn swap_restore(
        &self,
        xpub: String,
        derivation_path: Option<String>,
        gap_limit: Option<u32>,
    ) -> Result<Vec<SwapRestoreResponse>, Error> {
        Ok(self
            .inner
            .post_swap_restore(&xpub, derivation_path, gap_limit)
            .await?)
    }

    /// Highest swap-key derivation index the maker has seen for `xpub`
    /// (`-1` if none), so a restored wallet knows where to resume deriving.
    #[uniffi::method]
    pub async fn swap_restore_index(
        &self,
        xpub: String,
        derivation_path: Option<String>,
        gap_limit: Option<u32>,
    ) -> Result<SwapRestoreIndexResponse, Error> {
        Ok(self
            .inner
            .post_swap_restore_index(&xpub, derivation_path, gap_limit)
            .await?)
    }

    #[uniffi::method]
    pub fn ws(&self) -> SwapWsApi {
        SwapWsApi(Arc::new(self.inner.ws(BoltzWsConfig::default())))
    }
}

#[uniffi::remote(Record)]
pub struct TransactionInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta: Option<u64>,
}

#[uniffi::remote(Record)]
pub struct FailureReasonIncorrectAmounts {
    pub expected: u64,
    pub actual: u64,
}

#[uniffi::remote(Record)]
pub struct ChannelInfo {
    #[serde(rename = "fundingTransactionId")]
    pub funding_transaction_id: String,
    #[serde(rename = "fundingTransactionVout")]
    pub funding_transaction_vout: u64,
}

#[uniffi::remote(Record)]
pub struct SwapStatus {
    pub id: String,
    pub status: String,
    pub zero_conf_rejected: Option<bool>,
    pub transaction: Option<kaleidoswap::boltz::TransactionInfo>,
    pub failure_reason: Option<String>,
    pub failure_details: Option<kaleidoswap::boltz::FailureReasonIncorrectAmounts>,
    pub channel_info: Option<ChannelInfo>,
}

#[derive(Debug, uniffi::Object)]
pub struct SwapWsUpdates(Mutex<Receiver<SwapStatus>>);

#[uniffi::export(async_runtime = "tokio")]
impl SwapWsUpdates {
    #[uniffi::method]
    pub async fn next(self: Arc<Self>) -> Result<SwapStatus, Error> {
        let mut receiver = self.0.lock().await;
        receiver
            .recv()
            .await
            .map_err(|e| Error::Generic(e.to_string()))
    }
}

#[derive(uniffi::Object)]
pub struct SwapWsApi(Arc<boltz::BoltzWsApi>);

#[uniffi::export(async_runtime = "tokio")]
impl SwapWsApi {
    #[uniffi::constructor]
    pub fn new(ws_url: String) -> Self {
        Self(Arc::new(boltz::BoltzWsApi::new(
            ws_url,
            BoltzWsConfig::default(),
        )))
    }

    #[uniffi::method]
    pub async fn run_ws_loop(&self) {
        self.0.clone().run_ws_loop().await;
    }

    #[uniffi::method]
    pub fn updates(&self) -> SwapWsUpdates {
        SwapWsUpdates(Mutex::new(self.0.updates()))
    }

    /// Whether the socket is currently up. A mobile client that was
    /// backgrounded comes back to a dead socket with no error on it; poll this
    /// on resume and fall back to `get_swap` rather than waiting on updates
    /// that will never arrive.
    #[uniffi::method]
    pub async fn is_connected(&self) -> bool {
        self.0.is_connected().await
    }

    /// Stop `run_ws_loop`: close the socket and stop reconnecting, so the
    /// call returns. Dropping the object cannot do this while the loop runs.
    /// A stopped stream stays stopped.
    #[uniffi::method]
    pub async fn shutdown(&self) {
        self.0.shutdown().await
    }

    #[uniffi::method]
    pub async fn subscribe_swap(&self, swap_id: &str) -> Result<(), Error> {
        self.0.subscribe_swap(swap_id).await.map_err(|e| e.into())
    }
}

#[uniffi::remote(Enum)]
pub enum Side {
    Lockup,
    Claim,
}

#[uniffi::remote(Record)]
pub struct ChainSwapDetails {
    pub swap_tree: SwapTree,
    pub lockup_address: String,
    pub server_public_key: PublicKey,
    pub timeout_block_height: u32,
    pub amount: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blinding_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refund_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bip21: Option<String>,
    pub asset_id: Option<String>,
    pub fee_asset_id: Option<String>,
    pub claim_fee_output: Option<ClaimFeeOutput>,
}

/// The L-BTC claim-fee output a maker's Liquid lockup carries beside a
/// non-L-BTC asset.
#[uniffi::remote(Record)]
pub struct ClaimFeeOutput {
    pub asset_id: String,
    pub amount: u64,
}

#[uniffi::remote(Enum)]
pub enum SubSwapStates {
    Created,
    TransactionMempool,
    TransactionConfirmed,
    InvoiceSet,
    InvoicePaid,
    InvoicePending,
    InvoiceFailedToPay,
    TransactionClaimed,
    TransactionClaimPending,
    TransactionLockupFailed,
    SwapExpired,
}

#[derive(Debug, Record)]
pub struct CreateSubmarineRequest {
    pub from: Chain,
    pub to: Chain,
    #[uniffi(default = None)]
    pub from_currency: Option<Currency>,
    #[uniffi(default = None)]
    pub to_currency: Option<Currency>,
    pub invoice: String,
    pub refund_public_key: PublicKey,
    #[uniffi(default = None)]
    pub pair_hash: Option<String>,
    #[uniffi(default = None)]
    pub referral_id: Option<String>,
    /// The L-USDT asset the swap must carry, pinned locally and never sent
    /// to the maker. Liquid mainnet defaults to the canonical USDt and refuses
    /// any other value; testnet and regtest issue USDT per deployment, so
    /// there it is required. The maker's pair card is only cross-checked
    /// against it. Ignored unless a side is `L-USDT`.
    #[uniffi(default = None)]
    pub lusdt_asset_id: Option<String>,
    /// Expected RGB contract, pinned locally and never sent to the maker.
    #[uniffi(default = None)]
    pub rgb_contract_id: Option<String>,
    /// Local BTC collateral cap; defaults to 1000 sats. Never sent to the maker.
    #[uniffi(default = None)]
    pub rgb_max_htlc_sat: Option<u64>,
}

#[derive(Debug, Record)]
pub struct CreateReverseRequest {
    pub from: Chain,
    pub to: Chain,
    #[uniffi(default = None)]
    pub from_currency: Option<Currency>,
    #[uniffi(default = None)]
    pub to_currency: Option<Currency>,
    pub preimage_hash: String,
    pub claim_public_key: PublicKey,
    /// Sats to pay over Lightning. Exactly one of this and `onchain_amount`.
    #[uniffi(default = None)]
    pub invoice_amount: Option<u64>,
    /// The amount to receive on-chain: the maker locks exactly this much
    /// and its invoice asks what that costs. Exactly one of this and
    /// `invoice_amount`.
    #[uniffi(default = None)]
    pub onchain_amount: Option<u64>,
    /// Rate card the caller priced against, as submarine and chain accept.
    #[uniffi(default = None)]
    pub pair_hash: Option<String>,
    #[uniffi(default = None)]
    pub description: Option<String>,
    #[uniffi(default = None)]
    pub description_hash: Option<String>,
    #[uniffi(default = None)]
    pub address: Option<String>,
    #[uniffi(default = None)]
    pub address_signature: Option<String>,
    #[uniffi(default = None)]
    pub referral_id: Option<String>,
    /// The L-USDT asset the swap must carry, pinned locally and never sent
    /// to the maker. Liquid mainnet defaults to the canonical USDt and refuses
    /// any other value; testnet and regtest issue USDT per deployment, so
    /// there it is required. The maker's pair card is only cross-checked
    /// against it. Ignored unless a side is `L-USDT`.
    #[uniffi(default = None)]
    pub lusdt_asset_id: Option<String>,
    /// Expected RGB contract, pinned locally and never sent to the maker.
    #[uniffi(default = None)]
    pub rgb_contract_id: Option<String>,
}

#[uniffi::remote(Record)]
pub struct Leaf {
    pub output: String,
    pub version: u8,
}

#[uniffi::remote(Record)]
pub struct SwapTree {
    pub claim_leaf: Leaf,
    pub refund_leaf: Leaf,
}

fn rgb_contract_before_create(
    from: Currency,
    to: Currency,
    reverse: bool,
    contract_id: Option<&str>,
) -> Result<Option<&str>, Error> {
    if from != Currency::UsdtRgb && to != Currency::UsdtRgb {
        return Ok(None);
    }
    let expected = if reverse {
        (Currency::Btc, Currency::UsdtRgb)
    } else {
        (Currency::UsdtRgb, Currency::Btc)
    };
    if (from, to) != expected {
        return Err(Error::Generic("Unsupported USDT-RGB swap direction".into()));
    }
    match contract_id {
        Some(id) if !id.trim().is_empty() => Ok(Some(id)),
        _ => Err(Error::Generic(
            "USDT-RGB swaps require rgb_contract_id before creation".into(),
        )),
    }
}

/// The RGB allocation a KaleidoSwap `USDT-RGB` HTLC carries.
#[uniffi::remote(Record)]
pub struct RgbLock {
    #[uniffi(default = None)]
    pub cooperative_refund: Option<String>,
    pub asset_id: String,
    pub amount: u64,
    pub recipient_id: String,
    pub blinding: String,
    pub htlc_sat: u64,
    pub claim_fee_rate: Option<u64>,
    pub script_pubkey: String,
    pub min_confirmations: u8,
}

/// An RGB HTLC lock's consignment (base64) and the witness output it anchors
/// the lock to, handed over through the maker API.
#[uniffi::remote(Record)]
pub struct RgbLockConsignment {
    pub consignment: String,
    pub txid: String,
    pub vout: u32,
}

#[uniffi::remote(Record)]
pub struct InternalHopRef {
    pub payee_id: String,
}

#[uniffi::remote(Record)]
pub struct CreateSubmarineResponse {
    pub internal_hop: Option<InternalHopRef>,
    pub accept_zero_conf: bool,
    pub address: String,
    pub bip21: String,
    pub claim_public_key: PublicKey,
    pub expected_amount: u64,
    pub id: String,
    pub referral_id: Option<String>,
    pub swap_tree: SwapTree,
    pub timeout_block_height: u64,
    pub blinding_key: Option<String>,
    pub asset_id: Option<String>,
    pub fee_asset_id: Option<String>,
    /// Per-swap taker credential the KaleidoSwap maker issues once on
    /// creation. A `USDT-RGB` lock hand-over (`post_submarine_rgb_lock`) and
    /// cooperative refunds need it; persist it with the swap.
    pub swap_auth: Option<String>,
    /// The RGB allocation to lock, on a `USDT-RGB` route.
    pub rgb: Option<RgbLock>,
}

#[uniffi::remote(Record)]
pub struct CreateReverseResponse {
    pub id: String,
    pub invoice: Option<String>,
    pub swap_tree: SwapTree,
    pub lockup_address: String,
    pub refund_public_key: PublicKey,
    pub timeout_block_height: u32,
    pub onchain_amount: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blinding_key: Option<String>,
    pub asset_id: Option<String>,
    pub fee_asset_id: Option<String>,
    /// Per-swap taker credential the KaleidoSwap maker issues once on
    /// creation. A `USDT-RGB` lock hand-over (`get_reverse_rgb_lock`) needs
    /// it; persist it with the swap.
    pub swap_auth: Option<String>,
    /// The RGB allocation the maker locks, on a `USDT-RGB` route.
    pub rgb: Option<RgbLock>,
    pub claim_fee_output: Option<ClaimFeeOutput>,
}

#[derive(Debug, Record)]
pub struct CreateChainRequest {
    pub from: Chain,
    pub to: Chain,
    #[uniffi(default = None)]
    pub from_currency: Option<Currency>,
    #[uniffi(default = None)]
    pub to_currency: Option<Currency>,
    pub preimage_hash: String,
    pub claim_public_key: PublicKey,
    pub refund_public_key: PublicKey,
    #[uniffi(default = None)]
    pub user_lock_amount: Option<u64>,
    #[uniffi(default = None)]
    pub server_lock_amount: Option<u64>,
    #[uniffi(default = None)]
    pub pair_hash: Option<String>,
    #[uniffi(default = None)]
    pub referral_id: Option<String>,
    /// The L-USDT asset the swap must carry, pinned locally and never sent
    /// to the maker. Liquid mainnet defaults to the canonical USDt and refuses
    /// any other value; testnet and regtest issue USDT per deployment, so
    /// there it is required. The maker's pair card is only cross-checked
    /// against it. Ignored unless a side is `L-USDT`.
    #[uniffi(default = None)]
    pub lusdt_asset_id: Option<String>,
}

#[uniffi::remote(Record)]
pub struct CreateChainResponse {
    pub id: String,
    pub claim_details: ChainSwapDetails,
    pub lockup_details: ChainSwapDetails,
    /// Per-swap taker credential the KaleidoSwap maker issues once on
    /// creation, and the only thing that can accept a chain re-quote
    /// afterwards. Secret material: persist it with the swap — nothing,
    /// restore included, ever re-issues it.
    pub swap_auth: Option<String>,
}

/// Various limits of swap parameters
#[uniffi::remote(Record)]
pub struct PairLimits {
    /// Maximum swap amount
    pub maximal: u64,
    /// Minimum swap amount
    pub minimal: u64,
    /// Maximum amount allowed for zero-conf
    pub maximal_zero_conf: u64,
}

#[uniffi::remote(Record)]
pub struct SubmarinePairLimits {
    /// Maximum swap amount
    pub maximal: u64,
    /// Minimum swap amount
    pub minimal: u64,
    /// Maximum amount allowed for zero-conf
    pub maximal_zero_conf: u64,
    /// Minimum batch swap amount
    pub minimal_batched: Option<u64>,
}

#[uniffi::remote(Record)]
pub struct ReverseLimits {
    /// Maximum swap amount
    pub maximal: u64,
    /// Minimum swap amount
    pub minimal: u64,
}

#[uniffi::remote(Record)]
pub struct PairMinerFees {
    pub lockup: u64,
    pub claim: u64,
}

#[uniffi::remote(Record)]
pub struct ChainMinerFees {
    pub server: u64,
    pub user: PairMinerFees,
}

#[uniffi::remote(Record)]
pub struct ChainFees {
    pub percentage: f64,
    pub miner_fees: ChainMinerFees,
    /// The partner fee's part of `percentage`, when the request carried a
    /// partner `kld_` key whose partner sets one. `percentage` already
    /// includes it; this is the line to show.
    #[uniffi(default = None)]
    pub partner_percentage: Option<f64>,
}

#[uniffi::remote(Record)]
pub struct ReverseFees {
    pub percentage: f64,
    pub miner_fees: PairMinerFees,
    /// The partner fee's part of `percentage`, when the request carried a
    /// partner `kld_` key whose partner sets one. `percentage` already
    /// includes it; this is the line to show.
    #[uniffi(default = None)]
    pub partner_percentage: Option<f64>,
}

#[uniffi::remote(Record)]
pub struct SubmarineFees {
    /// The percentage of the "send amount" that is charged by Boltz as "Boltz Fee".
    pub percentage: f64,
    /// The network fees charged for locking up and claiming funds onchain. These values are absolute, denominated in 10 ** -8 of the quote asset.
    pub miner_fees: u64,
    /// The partner fee's part of `percentage`, when the request carried a
    /// partner `kld_` key whose partner sets one. `percentage` already
    /// includes it; this is the line to show.
    #[uniffi(default = None)]
    pub partner_percentage: Option<f64>,
    /// What the maker charges in place of `partner_percentage` when this swap
    /// pays the invoice of a reverse swap created on the same maker with the
    /// same key. `None` when the maker publishes no such rate.
    #[uniffi(default = None)]
    pub hop_partner_percentage: Option<f64>,
}

#[uniffi::remote(Record)]
pub struct ChainPair {
    /// Pair hash, representing an id for an asset-pair swap
    pub hash: String,
    /// The exchange rate of the pair
    pub rate: f64,
    /// The swap limits
    pub limits: PairLimits,
    /// Total fees required for the swap
    pub fees: ChainFees,
    pub from_asset_id: Option<String>,
    pub to_asset_id: Option<String>,
    pub fee_asset_id: Option<String>,
}

#[uniffi::remote(Record)]
pub struct ReversePair {
    /// Pair hash, representing an id for an asset-pair swap
    pub hash: String,
    /// The exchange rate of the pair
    pub rate: f64,
    /// The swap limits
    pub limits: ReverseLimits,
    /// Total fees required for the swap
    pub fees: ReverseFees,
    pub from_asset_id: Option<String>,
    pub to_asset_id: Option<String>,
    pub fee_asset_id: Option<String>,
}

#[uniffi::remote(Record)]
pub struct SubmarinePair {
    /// Pair hash, representing an id for an asset-pair swap
    pub hash: String,
    /// The exchange rate of the pair
    pub rate: f64,
    /// The swap limits
    pub limits: SubmarinePairLimits,
    /// Total fees required for the swap
    pub fees: SubmarineFees,
    pub from_asset_id: Option<String>,
    pub to_asset_id: Option<String>,
    pub fee_asset_id: Option<String>,
}

#[uniffi::remote(Record)]
pub struct GetSubmarinePairsResponse {
    pub pairs: HashMap<String, HashMap<String, SubmarinePair>>,
}

#[uniffi::remote(Record)]
pub struct GetReversePairsResponse {
    pub pairs: HashMap<String, HashMap<String, ReversePair>>,
}

#[uniffi::remote(Record)]
pub struct GetChainPairsResponse {
    pub pairs: HashMap<String, HashMap<String, ChainPair>>,
}

// ---------------------------------------------------------------------------
// Chain tip, fees, and per-swap lookups
// ---------------------------------------------------------------------------

#[uniffi::remote(Record)]
pub struct HeightResponse {
    #[serde(rename = "BTC")]
    pub btc: u32,
    #[serde(rename = "L-BTC")]
    pub lbtc: u32,
}

#[uniffi::remote(Record)]
pub struct GetFeeEstimationResponse {
    #[serde(rename = "BTC")]
    pub btc: f64,
    #[serde(rename = "L-BTC")]
    pub lbtc: f64,
}

#[uniffi::remote(Record)]
pub struct MrhResponse {
    pub bip21: String,
    pub signature: String,
}

#[uniffi::remote(Record)]
pub struct MrhDestination {
    pub address: String,
    pub amount_sat: u64,
}

#[uniffi::remote(Record)]
pub struct SubmarineSwapTxResp {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_block_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_eta: Option<u32>,
}

#[uniffi::remote(Record)]
pub struct SubmarineSwapPreimageResp {
    pub preimage: String,
}

#[uniffi::remote(Record)]
pub struct ReverseSwapTxResp {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
    pub timeout_block_height: u32,
}

#[uniffi::remote(Record)]
pub struct ChainSwapTx {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hex: Option<String>,
}

#[uniffi::remote(Record)]
pub struct ChainSwapTxTimeout {
    pub block_height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta: Option<u32>,
}

#[uniffi::remote(Record)]
pub struct ChainSwapTxLock {
    pub transaction: ChainSwapTx,
    pub timeout: ChainSwapTxTimeout,
}

#[uniffi::remote(Record)]
pub struct ChainSwapTxResp {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_lock: Option<ChainSwapTxLock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_lock: Option<ChainSwapTxLock>,
}

#[uniffi::remote(Record)]
pub struct TransactionResponse {
    pub id: String,
    pub hex: String,
}

#[uniffi::remote(Record)]
pub struct TransactionOut {
    pub id: String,
    pub vout: u32,
}

#[uniffi::remote(Record)]
pub struct SwapEvent {
    /// What happened, e.g. `invoice_issued`, `expired`.
    pub kind: String,
    /// Unix seconds.
    pub ts: i64,
    #[uniffi(default = None)]
    pub data: Option<SwapEventData>,
}

// Native callers receive open audit data as JSON text; WASM retains JSON values.
uniffi::custom_type!(SwapEventData, String, {
    remote,
    lower: |value| value.to_string(),
    try_lift: |value| serde_json::from_str(&value)
        .map_err(|error| Error::Generic(error.to_string()).into()),
});

#[uniffi::remote(Record)]
pub struct GetSwapResponse {
    pub status: String,
    pub zero_conf_rejected: Option<bool>,
    pub transaction: Option<TransactionResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub swap_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_details: Option<String>,
    /// The swap's history, oldest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<SwapEvent>>,
    #[uniffi(default = None)]
    pub payout: Option<SwapPayoutStatus>,
}

#[uniffi::remote(Record)]
pub struct SwapPayoutStatus {
    pub mode: String,
    pub destination: String,
    #[uniffi(default = None)]
    pub layer: Option<String>,
    #[uniffi(default = None)]
    pub reference: Option<String>,
}

#[uniffi::remote(Enum)]
pub enum QuoteSwapType {
    Submarine,
    Reverse,
    Chain,
}

#[uniffi::remote(Record)]
pub struct MakerQuoteRequest {
    pub swap_type: QuoteSwapType,
    pub pair_id: String,
    #[uniffi(default = None)]
    pub from_amount: Option<u64>,
    #[uniffi(default = None)]
    pub to_amount: Option<u64>,
}

#[uniffi::remote(Record)]
pub struct MakerQuoteFees {
    pub protocol: u64,
    pub network: u64,
    pub swap: u64,
    pub partner: u64,
    pub total: u64,
}

#[uniffi::remote(Record)]
pub struct MakerQuoteResponse {
    pub pair_id: String,
    pub from_amount: u64,
    pub to_amount: u64,
    pub gross_output: u64,
    pub fees: MakerQuoteFees,
    pub rate: f64,
    pub hash: String,
    pub valid_until: i64,
}

#[uniffi::remote(Record)]
pub struct GetQuoteResponse {
    /// Server lockup amount, in sat
    pub amount: u64,
}

// `Node` carries a `secp256k1::PublicKey`, which is a different type from the
// `bitcoin::key::PublicKey` the swap records use — the custom type registered
// in `swap.rs` does not cover it, so it gets its own lowering here.
uniffi::custom_type!(Secp256k1PublicKey, String, {
    remote,
    lower: |key| key.to_string(),
    try_lift: |val| match Secp256k1PublicKey::from_str(val.as_str()) {
        Ok(key) => Ok(key),
        Err(e) => Err(Error::Generic(e.to_string()).into()),
    },
});

#[uniffi::remote(Record)]
pub struct Node {
    /// The public key
    pub public_key: Secp256k1PublicKey,
    /// The public URIs
    pub uris: Vec<String>,
}

#[uniffi::remote(Record)]
pub struct GetNodesResponse {
    #[serde(rename = "BTC")]
    pub btc: HashMap<String, Node>,
}

// ---------------------------------------------------------------------------
// Recovery (`swap/restore`)
// ---------------------------------------------------------------------------

// Variant order is the FFI wire order — new variants go at the END. See the
// note on `Network` in `network.rs`.
#[uniffi::remote(Enum)]
pub enum SwapRestoreType {
    Reverse,
    Submarine,
    Chain,
    Unknown,
}

#[uniffi::remote(Record)]
pub struct ClaimDetails {
    #[uniffi(default = None)]
    pub detail_type: Option<String>,
    pub tree: SwapTree,
    pub amount: Option<u64>,
    pub key_index: u32,
    pub transaction: Option<TransactionOut>,
    pub lockup_address: String,
    pub server_public_key: String,
    pub timeout_block_height: u32,
    pub blinding_key: Option<String>,
    pub preimage_hash: String,
}

#[uniffi::remote(Record)]
pub struct RefundDetails {
    #[uniffi(default = None)]
    pub detail_type: Option<String>,
    pub tree: SwapTree,
    pub amount: Option<u64>,
    pub key_index: u32,
    pub transaction: Option<TransactionOut>,
    pub lockup_address: String,
    pub server_public_key: String,
    pub timeout_block_height: u32,
    pub blinding_key: Option<String>,
}

#[uniffi::remote(Record)]
pub struct SwapRestoreResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub swap_type: SwapRestoreType,
    pub status: String,
    pub created_at: u64,
    pub from: String,
    pub to: String,
    #[uniffi(default = None)]
    pub preimage_hash: Option<String>,
    /// Lightning invoice; boltz only returns it for submarine/reverse swaps.
    pub invoice: Option<String>,
    pub claim_details: Option<ClaimDetails>,
    pub refund_details: Option<RefundDetails>,
}

#[uniffi::remote(Record)]
pub struct SwapRestoreIndexResponse {
    pub index: i64,
}

/// Refuse to pay a reverse swap whose lockup timeout is mature or within
/// `min_headroom_blocks` of `current_height`, which must be the lockup chain's
/// tip from a `ChainClient` (`bitcoin_tip_height` / `liquid_tip_height`), not
/// the maker's `get_height`. Security review 2026-10-28, finding 2.
#[uniffi::export]
pub fn validate_reverse_timeout_headroom(
    response: CreateReverseResponse,
    current_height: u32,
    min_headroom_blocks: u32,
) -> Result<(), Error> {
    response
        .validate_timeout_headroom(current_height, min_headroom_blocks)
        .map_err(Error::from)
}

/// Refuse to fund a submarine swap whose refund timeout has passed at
/// `current_height` or, on mainnet, lies more than fourteen days ahead: the
/// lockup is ours again only at that timeout. `current_height` is the lockup
/// chain's tip from a trusted chain client.
#[uniffi::export]
pub fn validate_submarine_refund_timeout(
    response: CreateSubmarineResponse,
    chain: Chain,
    current_height: u32,
) -> Result<(), Error> {
    response
        .validate_refund_timeout(chain, current_height)
        .map_err(Error::from)
}

/// Refuse to fund a chain swap whose claim leg (`to_chain`, the server's
/// lock) is within `min_claim_headroom_blocks` of its timeout at `to_height`,
/// or whose lockup leg on `from_chain` does not outlast it or, on mainnet,
/// times out more than fourteen days ahead. Both heights come from trusted
/// chain clients.
#[uniffi::export]
pub fn validate_chain_timeout_headroom(
    response: CreateChainResponse,
    from_chain: Chain,
    from_height: u32,
    to_chain: Chain,
    to_height: u32,
    min_claim_headroom_blocks: u32,
) -> Result<(), Error> {
    response
        .validate_timeout_headroom(
            from_chain,
            from_height,
            to_chain,
            to_height,
            min_claim_headroom_blocks,
        )
        .map_err(Error::from)
}
