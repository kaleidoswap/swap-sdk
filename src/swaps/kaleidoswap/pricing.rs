//! Amounts, fees, addresses and invoices, checked before the maker is contacted.

use std::fmt;
use std::time::Duration;

use crate::error::Error;
use crate::network::{Chain as ChainKind, LiquidChain, Network};
use crate::swaps::boltz::{partner_fee_part, CreateSubmarineResponse, PairMinerFees};
use crate::util::unix_now;

use super::asset::{Asset, Layer};
use super::errors::{SwapError, SwapErrorCode};
use super::options::ReverseTimeoutHeadroom;
use super::quote::{Limits, QuoteRefusalReason, Refusal};

/// Blocks a reverse swap's lockup must have left before its timeout when
/// `start` hands out the invoice: room for the lockup to confirm, and then
/// the claim path's own safety margin, which refuses a claim this close to
/// the maker's refund ([`crate::swaps::ClaimPolicy`]: 6 on Bitcoin, 60 on
/// Liquid, roughly an hour each). An invoice whose lockup could not be
/// claimed in time is never one to pay. Twice the margin unless overridden,
/// and never below one and a half times the margin.
/// The fourteen-day bound assumes ten-minute Bitcoin blocks; test networks
/// (Mutinynet's thirty-second blocks) only get the timeout checked to lie
/// ahead of the tip.
pub(super) fn submarine_refund_timeout(
    network: Network,
    chain: ChainKind,
    response: &CreateSubmarineResponse,
    tip: u32,
) -> Result<(), Error> {
    if network == Network::Mainnet {
        return response.validate_timeout(chain, tip);
    }
    if response.timeout_block_height <= u64::from(tip) {
        return Err(Error::Protocol(format!(
            "Timeout already passed: {} at tip {tip}",
            response.timeout_block_height
        )));
    }
    Ok(())
}

pub(super) fn reverse_timeout_headroom(chain: ChainKind, overrides: ReverseTimeoutHeadroom) -> u32 {
    use crate::swaps::ClaimPolicy;
    let (margin, given) = match chain {
        ChainKind::Bitcoin(_) => (
            ClaimPolicy::BITCOIN_SAFETY_MARGIN_BLOCKS,
            overrides.bitcoin_blocks,
        ),
        ChainKind::Liquid(_) => (
            ClaimPolicy::LIQUID_SAFETY_MARGIN_BLOCKS,
            overrides.liquid_blocks,
        ),
    };
    given.map_or(2 * margin, |blocks| blocks.max(margin + margin / 2))
}

// ---------------------------------------------------------------------------
// Pricing and validation

/// `ceil(amount * percent / 100)`, percent as the maker publishes it (e.g. 0.5).
pub(super) fn percent_fee(amount: u64, percent: f64) -> u64 {
    let basis_points = (percent * 10_000.0).round() as u128;
    let scaled = amount as u128 * basis_points;
    scaled.div_ceil(1_000_000) as u64
}

/// A card's service fee on `amount`, as `(maker, partner)`.
///
/// `percent` is the card's `percentage`, which includes the partner fee, and
/// `partner_percent` its `partnerPercentage`. The maker charges the two
/// separately, `floor(P × amount) + floor(E × amount)`, so they are computed
/// separately here too: the maker's part rounded up as for an anonymous quote,
/// so a quote never understates what the swap costs, and the partner's part
/// exactly. A partner percentage the card's own percentage cannot hold is no
/// partner fee.
pub(super) fn split_service_fee(
    amount: u64,
    percent: f64,
    partner_percent: Option<f64>,
) -> (u64, u64) {
    let partner_percent = partner_percent.filter(|p| p.is_finite() && *p > 0.0 && *p <= percent);
    // Capped at the amount, never at a sentinel: a partner percentage of 100
    // or more is then the whole amount, which the callers' additions can hold.
    // (They refuse a card whose percentage is 100 or more before getting here.)
    let partner = partner_fee_part(amount, amount, partner_percent);
    let own = percent_fee(amount, percent - partner_percent.unwrap_or(0.0));
    (own, partner)
}

/// The smallest deposit that pays out `target` after `miner` and a service fee
/// of `floor(percent × deposit)`. A maker that floors the partner fee apart
/// from its own may ask for one unit less, never for more.
pub(super) fn deposit_covering(target: u64, miner: u64, percent: f64) -> u64 {
    let needed = target as u128 + miner as u128;
    let divisor = 1_000_000u128
        .saturating_sub((percent * 10_000.0).round() as u128)
        .max(1);
    let deposit = needed.saturating_sub(1) * 1_000_000 / divisor + 1;
    u64::try_from(deposit).unwrap_or(u64::MAX)
}

pub(super) fn miner_fee_total(fees: &PairMinerFees) -> u64 {
    fees.lockup + fees.claim
}

/// Parses `value` as an address (or BOLT11 invoice) of `asset`'s layer and
/// checks it belongs to `network`, so a malformed or wrong-network value is a
/// local error before the maker is contacted.
pub(super) fn check_address(
    value: &str,
    asset: &Asset,
    network: Network,
    what: &str,
) -> Result<(), SwapError> {
    let layer = asset.layer();
    let invalid = |e: &dyn fmt::Display| {
        SwapError::new(
            SwapErrorCode::InvalidDestination,
            format!("{what} {value} is not a valid {layer:?} address: {e}"),
        )
    };
    let wrong_network = || {
        SwapError::new(
            SwapErrorCode::WrongNetworkAddress,
            format!("{what} {value} is not a {network:?} {layer:?} address"),
        )
    };
    let on_network = match layer {
        Layer::Arkade | Layer::Spark => return Ok(()),
        Layer::Bitcoin => value
            .parse::<bitcoin::Address<bitcoin::address::NetworkUnchecked>>()
            .map_err(|e| invalid(&e))?
            .is_valid_for_network(network.into()),
        Layer::Liquid => {
            let address: elements::Address = value.parse().map_err(|e| invalid(&e))?;
            let expected: &'static elements::AddressParams = LiquidChain::from(network).into();
            *address.params == *expected
        }
        Layer::Lightning => {
            let invoice: lightning_invoice::Bolt11Invoice =
                value.trim().parse().map_err(|e| invalid(&e))?;
            invoice.currency() == lightning_currency(network)
        }
    };
    if on_network {
        Ok(())
    } else {
        Err(wrong_network())
    }
}

fn lightning_currency(network: Network) -> lightning_invoice::Currency {
    match network {
        Network::Mainnet => lightning_invoice::Currency::Bitcoin,
        Network::Testnet => lightning_invoice::Currency::BitcoinTestnet,
        Network::Signet => lightning_invoice::Currency::Signet,
        Network::Regtest => lightning_invoice::Currency::Regtest,
    }
}

/// What this layer reads off a BOLT11 invoice.
pub(super) struct InvoiceTerms {
    /// Satoshis, when the invoice names an amount.
    pub(super) amount_sat: Option<u64>,
    /// Unix seconds after which the invoice can no longer be paid.
    pub(super) expires_at: u64,
}

pub(super) fn decode_invoice(invoice: &str) -> Result<InvoiceTerms, SwapError> {
    let parsed: lightning_invoice::Bolt11Invoice = invoice.trim().parse().map_err(|e| {
        SwapError::new(
            SwapErrorCode::InvalidDestination,
            format!("invalid BOLT11: {e}"),
        )
    })?;
    Ok(InvoiceTerms {
        amount_sat: parsed.amount_milli_satoshis().map(|msat| msat / 1000),
        // `None` only when timestamp plus expiry overflows: never, in practice.
        expires_at: parsed.expires_at().map_or(u64::MAX, |at| at.as_secs()),
    })
}

/// Refuses an invoice with less than [`MIN_INVOICE_VALIDITY`] left, by the
/// local clock: the maker could not pay it in time, so a swap funded against
/// it could only be refunded.
pub(super) fn check_invoice_unexpired(terms: &InvoiceTerms) -> Result<(), SwapError> {
    let now = unix_now();
    let needed = MIN_INVOICE_VALIDITY.as_secs();
    if now.saturating_add(needed) >= terms.expires_at {
        let left = terms.expires_at.saturating_sub(now);
        return Err(SwapError::new(
            SwapErrorCode::InvoiceExpired,
            format!(
                "the invoice has {left} s of validity left and a swap needs more than {needed}; \
                 ask the payee for a new one"
            ),
        ));
    }
    Ok(())
}

/// The least validity an invoice must have left for a swap to be started
/// against it: room for the lockup to be funded and the maker to pay.
pub const MIN_INVOICE_VALIDITY: Duration = Duration::from_secs(600);

/// Why `pay → receive` is not one this layer routes, and where to go
/// instead. Every route the engine reaches is named, so the refusal is a
/// pointer rather than a dead end.
pub(super) fn unrouted(pay: &Asset, receive: &Asset) -> String {
    let either = |f: fn(&Asset) -> bool| f(pay) || f(receive);
    if either(|a| a.layer() == Layer::Spark) {
        format!("{pay} -> {receive}: this SDK does not settle on Spark; pay or receive the Lightning side from a Spark wallet instead")
    } else if either(|a| matches!(a, Asset::RgbLightning { .. })) {
        format!("{pay} -> {receive}: RGB over Lightning is served by the KaleidoSwap market API through an RGB Lightning node, not by this SDK")
    } else if either(|a| matches!(a, Asset::RgbOnchain { .. })) {
        format!("{pay} -> {receive} is an RGB swap, which this layer does not route yet; use the rgb module with an rgb-lib wallet")
    } else if either(|a| a.layer() == Layer::Arkade) {
        format!("{pay} -> {receive} rides the Arkade RFQ corridor, which this layer does not route yet; use the corridor module")
    } else if either(|a| *a == Asset::UsdtLiquid) {
        format!("{pay} -> {receive} needs a caller-funded Liquid spend, which this layer does not route yet; use SwapScript::prepare_liquid_claim")
    } else if pay.layer() != Layer::Lightning
        && receive.layer() != Layer::Lightning
        && pay.layer() != receive.layer()
    {
        format!("{pay} -> {receive} is a chain swap, which this layer does not route yet; use BoltzApiClientV2::post_chain_req")
    } else {
        format!("{pay} -> {receive} is not a route the maker serves")
    }
}

/// A pair card is the maker's input; a fee percentage outside `0..100`
/// cannot be priced and must not reach the arithmetic.
pub(super) fn unusable_percentage(from: &Asset, to: &Asset, percent: f64) -> Option<Refusal> {
    if percent.is_finite() && (0.0..100.0).contains(&percent) {
        return None;
    }
    Some(Refusal {
        from_asset: from.clone(),
        to_asset: to.clone(),
        reason: QuoteRefusalReason::PairUnavailable,
        limits: None,
        message: format!("the pair card for {from} -> {to} carries an unusable fee percentage"),
    })
}

pub(super) fn out_of_limits(
    from: &Asset,
    to: &Asset,
    amount: u64,
    limits: Limits,
) -> Option<Refusal> {
    let reason = if amount < limits.min {
        QuoteRefusalReason::AmountBelowMin
    } else if amount > limits.max {
        QuoteRefusalReason::AmountAboveMax
    } else {
        return None;
    };
    Some(Refusal {
        from_asset: from.clone(),
        to_asset: to.clone(),
        reason,
        limits: Some(limits),
        message: match reason {
            QuoteRefusalReason::AmountBelowMin => {
                format!("{amount} is below the pair minimum {}", limits.min)
            }
            _ => format!("{amount} is above the pair maximum {}", limits.max),
        },
    })
}
