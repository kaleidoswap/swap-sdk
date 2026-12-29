//! [`KaleidoSwap`]: quote, start and resume.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::network::esplora::{EsploraBitcoinClient, EsploraLiquidClient};
use crate::network::Network;
use crate::partner::{KaleidoMakerClient, KaleidoMakerClientOptions, MakerAttribution};
use crate::swaps::boltz::{
    partner_fee_part, BoltzApiClientV2, CreateReverseRequest, CreateSubmarineRequest, ReversePair,
    SubmarinePair,
};
use crate::util::unix_now;

use super::asset::Asset;
use super::errors::{SwapError, SwapErrorCode};
use super::flows::{default_chain_urls, DefaultFlows, MakerApi, SwapFlows};
use super::options::{FeeRules, KaleidoSwapOptions};
use super::pricing::{
    check_address, check_invoice_unexpired, decode_invoice, deposit_covering, miner_fee_total,
    out_of_limits, reverse_timeout_headroom, split_service_fee, submarine_refund_timeout, unrouted,
    unusable_percentage, MIN_INVOICE_VALIDITY,
};
use super::quote::{
    Amount, Fees, Limits, Protocol, Quote, QuoteAnswer, QuoteBinding, QuoteRefusalReason,
    QuoteRequest, Refusal, StartOptions,
};
use super::record::{CreateResponse, SwapPhase, SwapRecord, SwapState};
use super::signer::swap_preimage;
use super::swap::{is_plain_id, Env, Spend, Swap};

pub struct ResumeReport {
    /// Still in flight after one pass; follow each with `settled()` or `watch()`.
    pub resumed: Vec<Swap>,
    pub settled: Vec<SwapRecord>,
    pub refunded: Vec<SwapRecord>,
    pub failed: Vec<SwapRecord>,
    /// Swaps this pass could not move — the maker did not know them, a claim
    /// was refused — each with its error. They stay in the store, and one of
    /// them never stops the others from being resumed.
    pub errors: Vec<ResumeFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeFailure {
    pub id: String,
    pub error: SwapError,
}

pub struct KaleidoSwap {
    pub(super) env: Arc<Env>,
}

impl KaleidoSwap {
    /// The constructor. `maker_url` must be given on a network KaleidoSwap
    /// runs no maker on.
    pub fn new(options: KaleidoSwapOptions) -> Result<Self, SwapError> {
        let network = options.network;
        let base_url = match &options.maker_url {
            Some(url) => url.clone(),
            None => BoltzApiClientV2::default(network)
                .map_err(|e| {
                    SwapError::new(
                        SwapErrorCode::PairUnavailable,
                        format!("KaleidoSwap runs no maker on {network:?}; pass maker_url to name one ({e:?})"),
                    )
                })?
                .base_url()
                .to_string(),
        };
        let timeout = options.maker_timeout.unwrap_or(Duration::from_secs(30));
        let api = match &options.api_key {
            Some(api_key) => KaleidoMakerClient::new(KaleidoMakerClientOptions {
                maker_url: base_url,
                api_key: api_key.clone(),
                timeout: Some(timeout),
            })
            .map_err(|e| SwapError::from_core(e, None))?
            .into_inner(),
            None => BoltzApiClientV2::new(base_url, Some(timeout))
                .map_err(|e| SwapError::from_core(e, None))?,
        };
        let maker_url = api.base_url().to_string();
        let defaults = default_chain_urls(network);
        let bitcoin_url = options
            .bitcoin_esplora_url
            .clone()
            .or_else(|| defaults.map(|d| d.0.to_string()));
        let liquid_url = options
            .liquid_esplora_url
            .clone()
            .or_else(|| defaults.map(|d| d.1.to_string()));
        let (Some(bitcoin_url), Some(liquid_url)) = (bitcoin_url, liquid_url) else {
            return Err(SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!("no default chain access on {network:?}; pass bitcoin_esplora_url and liquid_esplora_url"),
            ));
        };
        let api = Arc::new(api);
        let flows = DefaultFlows::new(
            api.clone(),
            EsploraBitcoinClient::new(network.into(), &bitcoin_url, 30),
            EsploraLiquidClient::new(network.into(), &liquid_url, 30),
        );
        Self::with_seams(options, maker_url, api, Arc::new(flows))
    }

    /// The constructor tests use: the maker and the chain steps are whatever
    /// the caller passes. Fails only on fee options it cannot use.
    pub fn with_seams(
        options: KaleidoSwapOptions,
        maker_url: String,
        maker: Arc<dyn MakerApi>,
        flows: Arc<dyn SwapFlows>,
    ) -> Result<Self, SwapError> {
        let fee_rules = FeeRules::new(options.fee_sat_per_vb, options.fee_policy)?;
        Ok(Self {
            env: Arc::new(Env {
                network: options.network,
                maker_url,
                maker,
                store: options.store,
                signer: options.signer,
                flows,
                poll_interval: options.poll_interval.unwrap_or(Duration::from_secs(2)),
                quote_ttl: options.quote_ttl.unwrap_or(Duration::from_secs(600)),
                reverse_timeout_headroom: options.reverse_timeout_headroom.unwrap_or_default(),
                fee_rules,
                swap_locks: std::sync::Mutex::new(HashMap::new()),
            }),
        })
    }

    pub fn network(&self) -> Network {
        self.env.network
    }

    /// What the maker last answered in
    /// [`ATTRIBUTION_HEADER`](crate::partner::ATTRIBUTION_HEADER): with
    /// [`KaleidoSwapOptions::api_key`] set, [`MakerAttribution::ApiKey`] when
    /// the maker priced or stored the request for that partner, and
    /// [`MakerAttribution::Unattributed`] when it did not recognise the key
    /// and answered with the public price. See
    /// [`BoltzApiClientV2::last_attribution`].
    pub fn last_attribution(&self) -> Option<MakerAttribution> {
        self.env.maker.last_attribution()
    }

    /// Prices `pay → receive`. The two sides decide the protocol; the
    /// amount has to be the kind that protocol is priced by.
    pub async fn quote(&self, request: QuoteRequest) -> Result<QuoteAnswer, SwapError> {
        let QuoteRequest {
            pay,
            receive,
            amount,
        } = request;
        let on_chain_btc = |a: &Asset| matches!(a, Asset::BtcOnchain | Asset::BtcLiquid);
        if pay == Asset::BtcLightning && on_chain_btc(&receive) {
            let (amount, fixes_receive) = match amount {
                Amount::Pay(amount) => (amount, false),
                Amount::Receive(amount) => (amount, true),
                Amount::Invoice(_) => {
                    return Err(SwapError::new(
                        SwapErrorCode::InvalidAmount,
                        format!("{pay} -> {receive} is priced by an amount: pass Amount::Pay or Amount::Receive, not an invoice"),
                    ))
                }
            };
            return self
                .quote_reverse(pay, receive, amount, fixes_receive)
                .await;
        }
        if on_chain_btc(&pay) && receive == Asset::BtcLightning {
            let Amount::Invoice(invoice) = amount else {
                return Err(SwapError::new(
                    SwapErrorCode::InvalidDestination,
                    format!("{pay} -> {receive} is priced against the invoice it pays: pass Amount::Invoice"),
                ));
            };
            return self.quote_submarine(pay, receive, invoice).await;
        }
        let message = unrouted(&pay, &receive);
        Ok(QuoteAnswer::Refusal(Refusal {
            from_asset: pay,
            to_asset: receive,
            reason: QuoteRefusalReason::PairUnavailable,
            limits: None,
            message,
        }))
    }

    fn expires_at(&self) -> u64 {
        unix_now() + self.env.quote_ttl.as_secs()
    }

    async fn quote_reverse(
        &self,
        from: Asset,
        to: Asset,
        amount: u64,
        fixes_receive: bool,
    ) -> Result<QuoteAnswer, SwapError> {
        let pairs = self
            .env
            .maker
            .reverse_pairs()
            .await
            .map_err(|e| SwapError::from_core(e, None))?;
        let Some(card): Option<ReversePair> =
            pairs.get(from.boltz_symbol()?, to.boltz_symbol()?).cloned()
        else {
            return Ok(QuoteAnswer::Refusal(Refusal {
                message: format!("the maker does not advertise {from} -> {to}"),
                from_asset: from,
                to_asset: to,
                reason: QuoteRefusalReason::PairUnavailable,
                limits: None,
            }));
        };
        let percent = card.fees.percentage;
        if let Some(refusal) = unusable_percentage(&from, &to, percent) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        let miner = miner_fee_total(&card.fees.miner_fees);
        let from_amount = if fixes_receive {
            // Invert `to = from - ceil(from * pct) - miner`. Rounding up makes
            // this the most the maker may invoice: `start` asks it for exactly
            // `amount` and refuses an invoice above this.
            let gross = (amount + miner) as u128 * 1_000_000;
            let divisor = 1_000_000u128 - (percent * 10_000.0).round() as u128;
            gross.div_ceil(divisor) as u64
        } else {
            amount
        };
        let (mut own_fee, partner_fee) =
            split_service_fee(from_amount, percent, card.fees.partner_percentage);
        let mut to_amount = from_amount.saturating_sub(own_fee + partner_fee + miner);
        if fixes_receive && to_amount > amount {
            // The maker keeps what the rounded-up input buys beyond the
            // target, so it counts as its fee: `from − to` still adds up.
            own_fee += to_amount - amount;
            to_amount = amount;
        }
        let limits = Limits {
            min: card.limits.minimal,
            max: card.limits.maximal,
        };
        if let Some(refusal) = out_of_limits(&from, &to, from_amount, limits) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        Ok(QuoteAnswer::Quote(Quote {
            protocol: Protocol::BoltzReverse,
            from_asset: from,
            to_asset: to,
            from_amount,
            to_amount,
            fees: Fees {
                maker: own_fee,
                miner,
                partner: partner_fee,
            },
            limits,
            expires_at: self.expires_at(),
            binding: QuoteBinding {
                pair_hash: card.hash,
                invoice: None,
                zero_conf_limit: 0,
                exact_receive: fixes_receive,
            },
        }))
    }

    async fn quote_submarine(
        &self,
        from: Asset,
        to: Asset,
        invoice: String,
    ) -> Result<QuoteAnswer, SwapError> {
        check_address(&invoice, &to, self.env.network, "invoice")?;
        let terms = decode_invoice(&invoice)?;
        check_invoice_unexpired(&terms)?;
        let Some(to_amount) = terms.amount_sat else {
            return Err(SwapError::new(
                SwapErrorCode::InvalidAmount,
                "the invoice carries no amount; a submarine swap needs one",
            ));
        };
        let pairs = self
            .env
            .maker
            .submarine_pairs()
            .await
            .map_err(|e| SwapError::from_core(e, None))?;
        let Some(card): Option<SubmarinePair> =
            pairs.get(from.boltz_symbol()?, to.boltz_symbol()?).cloned()
        else {
            return Ok(QuoteAnswer::Refusal(Refusal {
                message: format!("the maker does not advertise {from} -> {to}"),
                from_asset: from,
                to_asset: to,
                reason: QuoteRefusalReason::PairUnavailable,
                limits: None,
            }));
        };
        let percent = card.fees.percentage;
        if let Some(refusal) = unusable_percentage(&from, &to, percent) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        let miner = card.fees.miner_fees;
        let (from_amount, own_fee, partner_fee) = if from == Asset::BtcLiquid {
            // The maker charges a Liquid deposit on the amount locked.
            let from_amount = deposit_covering(to_amount, miner, percent);
            let fee = from_amount - to_amount - miner;
            let partner = partner_fee_part(fee, from_amount, card.fees.partner_percentage);
            (from_amount, fee - partner, partner)
        } else {
            let (own, partner) =
                split_service_fee(to_amount, percent, card.fees.partner_percentage);
            (to_amount + own + partner + miner, own, partner)
        };
        let limits = Limits {
            min: card.limits.minimal,
            max: card.limits.maximal,
        };
        if let Some(refusal) = out_of_limits(&from, &to, to_amount, limits) {
            return Ok(QuoteAnswer::Refusal(refusal));
        }
        Ok(QuoteAnswer::Quote(Quote {
            protocol: Protocol::BoltzSubmarine,
            from_asset: from,
            to_asset: to,
            from_amount,
            to_amount,
            fees: Fees {
                maker: own_fee,
                miner,
                partner: partner_fee,
            },
            limits,
            // A quote lasts no longer than the invoice it was priced against
            // stays usable.
            expires_at: self.expires_at().min(
                terms
                    .expires_at
                    .saturating_sub(MIN_INVOICE_VALIDITY.as_secs()),
            ),
            binding: QuoteBinding {
                pair_hash: card.hash,
                invoice: Some(invoice),
                zero_conf_limit: card.limits.maximal_zero_conf,
                exact_receive: false,
            },
        }))
    }

    /// Creates the swap against `quote`, verifies the lockup against our own
    /// key and, for a reverse swap, that its timeout leaves room to confirm
    /// and claim, persists the record, then returns. Nothing is funded or
    /// paid here — that is the caller's step, via [`Swap::action`].
    pub async fn start(&self, quote: &Quote, options: StartOptions) -> Result<Swap, SwapError> {
        if unix_now() > quote.expires_at {
            return Err(SwapError::new(
                SwapErrorCode::QuoteExpired,
                "the quote has expired; ask for a new one",
            ));
        }
        let reverse = quote.protocol == Protocol::BoltzReverse;
        if !matches!(
            quote.protocol,
            Protocol::BoltzReverse | Protocol::BoltzSubmarine
        ) {
            return Err(SwapError::new(
                SwapErrorCode::PairUnavailable,
                format!("{:?} is not started by this layer", quote.protocol),
            ));
        }
        let destination = match (&quote.binding.invoice, &options.destination) {
            (Some(invoice), Some(given)) if given != invoice => {
                return Err(SwapError::new(
                    SwapErrorCode::InvalidDestination,
                    "destination differs from the invoice the quote was priced against",
                ))
            }
            (Some(invoice), _) => invoice.clone(),
            (None, Some(given)) => given.clone(),
            (None, None) => {
                return Err(SwapError::new(
                    SwapErrorCode::InvalidDestination,
                    "destination is required",
                ))
            }
        };
        check_address(
            &destination,
            &quote.to_asset,
            self.env.network,
            "destination",
        )?;
        if !reverse {
            // The quote is the caller's value: the invoice it carries is
            // checked again here rather than trusted to its `expires_at`.
            check_invoice_unexpired(&decode_invoice(&destination)?)?;
            let Some(refund) = &options.refund_address else {
                return Err(SwapError::new(
                    SwapErrorCode::RefundAddressRequired,
                    format!(
                        "a swap from {} needs a refund_address on its chain",
                        quote.from_asset
                    ),
                ));
            };
            check_address(
                refund,
                &quote.from_asset,
                self.env.network,
                "refund_address",
            )?;
        }

        let (from_symbol, to_symbol) = (
            quote.from_asset.boltz_symbol()?,
            quote.to_asset.boltz_symbol()?,
        );

        let swap_index = self.fresh_index().await?;
        let swap_pubkey = self.env.signer.public_key(swap_index).await?;
        // A reverse swap's preimage mixes in fresh random bytes kept on its
        // record, so it never depends on the store's index alone.
        let preimage_salt = reverse.then(|| {
            use bitcoin::hex::DisplayHex;
            crate::util::secrets::rng_32b().to_lower_hex_string()
        });
        let preimage = swap_preimage(
            self.env.signer.as_ref(),
            swap_index,
            preimage_salt.as_deref(),
        )
        .await?;
        let pubkey = bitcoin::PublicKey::new(swap_pubkey);

        let (id, response, zero_conf_limit) = if reverse {
            // The terms the quote was priced on must still be the maker's.
            let pairs = self
                .env
                .maker
                .reverse_pairs()
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            let card = pairs
                .get(from_symbol, to_symbol)
                .filter(|card| card.hash == quote.binding.pair_hash)
                .cloned()
                .ok_or_else(|| {
                    SwapError::new(
                        SwapErrorCode::QuoteExpired,
                        "the pair terms changed since the quote; ask for a new one",
                    )
                })?;
            let request = CreateReverseRequest {
                from: from_symbol.to_string(),
                to: to_symbol.to_string(),
                claim_public_key: pubkey,
                invoice: None,
                invoice_amount: (!quote.binding.exact_receive).then_some(quote.from_amount),
                onchain_amount: quote.binding.exact_receive.then_some(quote.to_amount),
                preimage_hash: Some(preimage.sha256),
                pair_hash: Some(quote.binding.pair_hash.clone()),
                description: None,
                description_hash: None,
                address: None,
                address_signature: None,
                referral_id: None,
                webhook: None,
                claim_fee_output: None,
            };
            let r = self
                .env
                .maker
                .create_reverse(request.clone())
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            // The invoice must carry the amount we asked for, and the payout
            // must be at least what the accepted terms promise.
            r.validate_amounts(&request, Some(&card)).map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!("the maker's response does not match the request: {e:?}"),
                    &r.id,
                )
            })?;
            if r.onchain_amount < quote.to_amount {
                return Err(SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!(
                        "the maker would pay out {} but the quote promised {}",
                        r.onchain_amount, quote.to_amount
                    ),
                    &r.id,
                ));
            }
            if quote.binding.exact_receive {
                // The maker chose the invoice; it may not ask more than the
                // quote said the payer would pay.
                let invoiced = r.invoice_amount_sat().map_err(|e| {
                    SwapError::for_swap(
                        SwapErrorCode::LockupMismatch,
                        format!("the maker's invoice cannot be checked: {e:?}"),
                        &r.id,
                    )
                })?;
                if invoiced > quote.from_amount {
                    return Err(SwapError::for_swap(
                        SwapErrorCode::LockupMismatch,
                        format!(
                            "the maker invoices {invoiced} but the quote said {}",
                            quote.from_amount
                        ),
                        &r.id,
                    ));
                }
            }
            // No address signature was sent, so the invoice has no reason to
            // route a payer on-chain: one carrying a magic routing hint is
            // refused before it is handed out.
            if let Some(invoice) = r.invoice.as_deref() {
                crate::swaps::magic_routing::ensure_no_magic_routing_hint(invoice).map_err(
                    |e| {
                        SwapError::for_swap(
                            SwapErrorCode::LockupMismatch,
                            format!("the maker's invoice is refused: {e:?}"),
                            &r.id,
                        )
                    },
                )?;
            }
            (r.id.clone(), CreateResponse::BoltzReverse(r), None)
        } else {
            // The zero-conf limit kept on the record is the maker's, read from
            // the pair terms the quote was priced on, not the caller's copy.
            let pairs = self
                .env
                .maker
                .submarine_pairs()
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            let card = pairs
                .get(
                    quote.from_asset.boltz_symbol()?,
                    quote.to_asset.boltz_symbol()?,
                )
                .filter(|card| card.hash == quote.binding.pair_hash)
                .cloned()
                .ok_or_else(|| {
                    SwapError::new(
                        SwapErrorCode::QuoteExpired,
                        "the pair terms changed since the quote; ask for a new one",
                    )
                })?;
            let r = self
                .env
                .maker
                .create_submarine(&CreateSubmarineRequest {
                    from: from_symbol.to_string(),
                    to: to_symbol.to_string(),
                    invoice: destination.clone(),
                    refund_public_key: pubkey,
                    pair_hash: Some(quote.binding.pair_hash.clone()),
                    referral_id: None,
                    webhook: None,
                })
                .await
                .map_err(|e| SwapError::from_core(e, None))?;
            // We fund exactly what the quote said, never more.
            if r.expected_amount > quote.from_amount {
                return Err(SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!(
                        "the maker asks for {} but the quote said {}",
                        r.expected_amount, quote.from_amount
                    ),
                    &r.id,
                ));
            }
            (
                r.id.clone(),
                CreateResponse::BoltzSubmarine(r),
                Some(card.limits.maximal_zero_conf),
            )
        };
        if !is_plain_id(&id) {
            return Err(SwapError::new(
                SwapErrorCode::MakerRejected,
                format!("the maker returned an unusable swap id: {id}"),
            ));
        }

        let now = unix_now();
        let record = SwapRecord {
            id: id.clone(),
            protocol: quote.protocol,
            network: self.env.network,
            maker_url: self.env.maker_url.clone(),
            from_asset: quote.from_asset.clone(),
            to_asset: quote.to_asset.clone(),
            phase: SwapPhase::Created,
            raw_status: "swap.created".to_string(),
            created_at: now,
            updated_at: now,
            state: SwapState {
                swap_index,
                response,
                destination,
                refund_address: options.refund_address,
                claim_txid: None,
                refund_txid: None,
                pending_claim: None,
                pending_refund: None,
                claim_started: false,
                funded_seen: false,
                zero_conf_limit,
                claim_fee_rate: None,
                preimage_salt,
            },
        };

        // A tree we could not claim or refund has to fail here, before
        // anything is funded — not after. Checked on the record exactly as
        // the store will hold it, so a restart rebuilds the same tree.
        self.env
            .flows
            .verify_lockup(&record, &swap_pubkey, &preimage)
            .map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!("the maker's lockup does not match our key: {e:?}"),
                    &id,
                )
            })?;

        // A reverse swap hands out an invoice to pay; its lockup has to leave
        // time to confirm and be claimed before the maker can take it back.
        // Measured against our own chain client, never the maker's heights.
        if let CreateResponse::BoltzReverse(r) = &record.state.response {
            let chain = DefaultFlows::chain_kind(&record);
            let tip = self
                .env
                .flows
                .lockup_tip_height(&record)
                .await
                .map_err(|e| {
                    SwapError::for_swap(
                        SwapErrorCode::ChainUnreachable,
                        format!(
                            "could not read the {chain:?} tip to check the lockup timeout: {e:?}"
                        ),
                        &id,
                    )
                })?;
            let headroom = reverse_timeout_headroom(chain, self.env.reverse_timeout_headroom);
            r.validate_timeout_headroom(tip, headroom).map_err(|_| {
                SwapError::for_swap(
                    SwapErrorCode::SwapExpired,
                    format!(
                        "the maker's lockup times out at block {}, {} blocks after the tip at {tip}; \
                         paying needs at least {headroom} to confirm and claim, so the invoice was not handed out",
                        r.timeout_block_height,
                        r.timeout_block_height.saturating_sub(tip),
                    ),
                    &id,
                )
            })?;
        }

        // Nor is it handed out while the claim it leads to would be refused
        // for its fee, or while that fee cannot be read.
        if reverse {
            Swap::new(self.env.clone(), record.clone())
                .spend_fee_rate(Spend::Claim, &record)
                .await?;
        }

        // A submarine's lockup is ours to refund: its timeout must still lie
        // ahead, and on mainnet within the fourteen days a refund may wait.
        if let CreateResponse::BoltzSubmarine(r) = &record.state.response {
            let chain = DefaultFlows::chain_kind(&record);
            let tip = self
                .env
                .flows
                .lockup_tip_height(&record)
                .await
                .map_err(|e| {
                    SwapError::for_swap(
                        SwapErrorCode::ChainUnreachable,
                        format!(
                            "could not read the {chain:?} tip to check the refund timeout: {e:?}"
                        ),
                        &id,
                    )
                })?;
            submarine_refund_timeout(self.env.network, chain, r, tip).map_err(|e| {
                SwapError::for_swap(
                    SwapErrorCode::LockupMismatch,
                    format!("the maker's refund timeout is unusable: {e:?}"),
                    &id,
                )
            })?;
        }

        // swap_auth rides in the response, issued once. This write is the one
        // that keeps it, and it never replaces an existing record.
        let created = self
            .env
            .store
            .create(&record)
            .await
            .map_err(|e| SwapError {
                code: SwapErrorCode::StoreFailed,
                message: format!("could not persist swap {}: {}", record.id, e.message),
                swap_id: Some(record.id.clone()),
            })?;
        if !created {
            return Err(SwapError::for_swap(
                SwapErrorCode::MakerRejected,
                "the maker returned a swap id already present in the store",
                &record.id,
            ));
        }
        let swap = Swap::new(self.env.clone(), record);
        swap.persist(|r| r.phase = SwapPhase::AwaitingFunding)
            .await?;
        Ok(swap)
    }

    /// The store's next index that none of its records uses. A counter that
    /// went back, as a store restored or rebuilt around older records leaves
    /// it, is skipped past rather than trusted.
    async fn fresh_index(&self) -> Result<u64, SwapError> {
        let used: std::collections::BTreeSet<u64> = self
            .env
            .store
            .list()
            .await?
            .iter()
            .map(|r| r.state.swap_index)
            .collect();
        for _ in 0..=used.len() {
            let index = self.env.store.next_index().await?;
            if !used.contains(&index) {
                return Ok(index);
            }
        }
        Err(SwapError::new(
            SwapErrorCode::StoreFailed,
            "the store keeps handing out indexes its own records already use",
        ))
    }

    /// A swap this instance or an earlier one started, by id.
    pub async fn swap(&self, id: &str) -> Result<Swap, SwapError> {
        match self.env.store.get(id).await? {
            Some(record) => {
                self.env.validate_record(&record, Some(id))?;
                Ok(Swap::new(self.env.clone(), record))
            }
            None => Err(SwapError::for_swap(
                SwapErrorCode::SwapNotFound,
                format!("no swap {id} in the store"),
                id,
            )),
        }
    }

    /// Picks every non-terminal record out of the store, asks the maker where
    /// each stands, and moves it one step: claims what is claimable, refunds
    /// what is refundable, reports the rest. Call it at startup, before
    /// anything else. It does not wait for funding or confirmations — the
    /// `resumed` handles do, when followed.
    pub async fn resume(&self) -> Result<ResumeReport, SwapError> {
        let mut report = ResumeReport {
            resumed: vec![],
            settled: vec![],
            refunded: vec![],
            failed: vec![],
            errors: vec![],
        };
        for record in self.env.store.list().await? {
            if record.phase.is_terminal() {
                continue;
            }
            let id = record.id.clone();
            if let Err(error) = self.env.validate_record(&record, Some(&id)) {
                report.errors.push(ResumeFailure { id, error });
                continue;
            }
            let swap = Swap::new(self.env.clone(), record);
            let after = match swap.tick().await {
                Ok(after) => after,
                Err(error) => {
                    report.errors.push(ResumeFailure { id, error });
                    continue;
                }
            };
            match after.phase {
                SwapPhase::Settled => report.settled.push(after),
                SwapPhase::Refunded => report.refunded.push(after),
                SwapPhase::Failed => report.failed.push(after),
                _ => report.resumed.push(swap),
            }
        }
        Ok(report)
    }
}
