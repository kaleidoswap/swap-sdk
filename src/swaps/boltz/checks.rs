//! Checks a create response has to pass before anything is paid or signed.

use super::*;

pub(super) fn check_limits_within(
    maximal: u64,
    minimal: u64,
    output_amount: u64,
) -> Result<(), Error> {
    if output_amount < minimal {
        return Err(Error::Protocol(format!(
            "Output amount is below minimum {minimal}"
        )));
    }
    if output_amount > maximal {
        return Err(Error::Protocol(format!(
            "Output amount is above maximum {maximal}"
        )));
    }
    Ok(())
}

/// A create response's script must commit to our preimage hash.
pub(super) fn ensure_hashlock(
    actual: &hash160::Hash,
    expected: &hash160::Hash,
) -> Result<(), Error> {
    if actual != expected {
        return Err(Error::Protocol(format!(
            "Hash160 mismatch: {actual},{expected}"
        )));
    }
    Ok(())
}

/// The plain Bitcoin validators take BTC only. A USDT-RGB swap needs the
/// contract id the caller expects, which only `validate_rgb` takes, and a BTC
/// swap must not come back carrying an RGB lock: its HTLC could then only be
/// spent through the colored flow.
pub(super) fn ensure_plain_btc_response(
    currency: Currency,
    rgb: Option<&RgbLock>,
) -> Result<(), Error> {
    match (currency, rgb) {
        (Currency::Btc, None) => Ok(()),
        (Currency::Btc, Some(_)) => Err(Error::Protocol(
            "BTC swap response carries an RGB lock".to_string(),
        )),
        (Currency::UsdtRgb, _) => Err(Error::Protocol(
            "USDT-RGB swaps are validated with validate_rgb, which pins the contract id"
                .to_string(),
        )),
        (currency, _) => Err(Error::Protocol(format!(
            "Currency {currency} is not valid for chain BTC"
        ))),
    }
}

/// The payment URI a create response carries for the user's lockup must ask for
/// exactly what the validated response does. An empty one is absent.
pub(super) fn ensure_bip21(
    swap: &str,
    bip21: &str,
    lockup_address: &str,
    expected_amount: u64,
    asset_id: Option<&str>,
) -> Result<(), Error> {
    if bip21.is_empty() {
        return Ok(());
    }
    let mismatch = |what: &str| {
        Error::Protocol(format!(
            "{swap} swap bip21 {what} disagrees with the validated response"
        ))
    };
    let (scheme, rest) = bip21.split_once(':').ok_or_else(|| mismatch("scheme"))?;
    let liquid_scheme = match scheme.to_ascii_lowercase().as_str() {
        "bitcoin" => false,
        "liquidnetwork" | "liquidtestnet" => true,
        _ => return Err(mismatch("scheme")),
    };
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    if address != lockup_address {
        return Err(mismatch("address"));
    }
    let mut amount_seen = false;
    let mut asset_seen = false;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').ok_or_else(|| mismatch("parameter"))?;
        // A wallet may percent-decode what this check reads literally, so
        // an encoded key or a value it interprets is refused outright.
        if key.contains('%') {
            return Err(mismatch("parameter"));
        }
        match key.to_ascii_lowercase().as_str() {
            "amount" => {
                let parsed = bitcoin::Amount::from_str_in(value, bitcoin::Denomination::Bitcoin)
                    .map_err(|_| mismatch("amount"))?;
                if amount_seen || parsed.to_sat() != expected_amount {
                    return Err(mismatch("amount"));
                }
                amount_seen = true;
            }
            "assetid" | "asset" => {
                // A response without an assetId funds L-BTC, whose asset id
                // the maker still names on Liquid; it has to be the policy
                // asset of one of the Liquid networks.
                let matches = !value.contains('%')
                    && match asset_id {
                        Some(asset_id) => value.eq_ignore_ascii_case(asset_id),
                        None => {
                            liquid_scheme
                                && [
                                    LiquidChain::Liquid,
                                    LiquidChain::LiquidTestnet,
                                    LiquidChain::LiquidRegtest,
                                ]
                                .iter()
                                .any(|chain| {
                                    value.eq_ignore_ascii_case(&chain.bitcoin().to_string())
                                })
                        }
                    };
                if asset_seen || !matches {
                    return Err(mismatch("asset"));
                }
                asset_seen = true;
            }
            "label" | "message" => {}
            _ => return Err(mismatch("parameter")),
        }
    }
    if !amount_seen {
        return Err(mismatch("amount"));
    }
    if asset_id.is_some() && !asset_seen {
        return Err(mismatch("asset"));
    }
    Ok(())
}

/// The Lightning network a swap on `chain` settles on: the Bitcoin network of
/// the chain itself, or the Bitcoin network a Liquid network is pegged to.
fn expected_invoice_network(chain: Chain) -> bitcoin::Network {
    match Network::from(chain) {
        Network::Mainnet => bitcoin::Network::Bitcoin,
        Network::Testnet => bitcoin::Network::Testnet,
        Network::Signet => bitcoin::Network::Signet,
        Network::Regtest => bitcoin::Network::Regtest,
    }
}

/// A maker-issued invoice must be for the network the swap was created on.
pub(super) fn ensure_invoice_network(invoice: &Bolt11Invoice, chain: Chain) -> Result<(), Error> {
    let expected = expected_invoice_network(chain);
    let actual = invoice.network();
    if actual != expected {
        return Err(Error::Protocol(format!(
            "Invoice is for network {actual}, swap is on {expected}"
        )));
    }
    Ok(())
}

/// The least the maker can pay for `amount` of the input asset.
///
/// A card's fees are denominated in the payout's units, the same as
/// [`maximum_funding`]. `total_fees` is the card's fee function, charged on
/// the converted notional `floor(amount × rate)`, not on the lock amount.
/// At rate 1 this is `amount − total_fees(amount)`. It still over-deducts
/// (the card's total includes fees the caller pays itself, such as its own
/// claim), so a legitimate response clears the floor with room.
pub(super) fn minimum_payout(
    amount: u64,
    rate: f64,
    total_fees: impl Fn(u64) -> u64,
) -> Result<u64, Error> {
    let converted = convert_at_rate(amount, rate)?;
    let fees = total_fees(converted);
    if fees >= converted {
        // A floor of zero would accept any claim: a card whose fees take the
        // whole payout (a percentage of 100 or more, or fees that saturate)
        // prices nothing the caller can check.
        return Err(Error::Protocol(
            "Pair fees do not leave a payout".to_string(),
        ));
    }
    Ok(converted - fees)
}

/// The most a caller can be asked to lock for a `payout` under a rate card.
///
/// A card's fees are denominated in the payout's units, so they are added to
/// the payout before converting back at `rate`. `total_fees` is the card's
/// fee for an amount: it is charged on the gross amount (payout plus fees),
/// the smallest one that still covers its own fee, which also bounds a maker
/// that charges the percentage on the payout alone. A pair with a rate other
/// than 1 gets one unit of slack for rounding the rate.
pub(super) fn maximum_funding(
    payout: u64,
    rate: f64,
    total_fees: impl Fn(u64) -> u64,
) -> Result<u64, Error> {
    if !(rate.is_finite() && rate > 0.0) {
        return Err(Error::Protocol(format!("Pair rate {rate} is not usable")));
    }
    let mut gross = payout.saturating_add(total_fees(payout));
    let mut settled = false;
    for _ in 0..64 {
        let next = payout.saturating_add(total_fees(gross));
        if next == u64::MAX {
            break;
        }
        if next <= gross {
            settled = true;
            break;
        }
        gross = next;
    }
    if !settled || gross == u64::MAX {
        return Err(Error::Protocol(
            "Pair fees do not leave a payout".to_string(),
        ));
    }
    let converted = ((gross as f64) / rate).ceil();
    if !converted.is_finite() || converted >= u64::MAX as f64 {
        return Err(Error::Protocol(
            "Pair rate conversion overflows".to_string(),
        ));
    }
    let slack = u64::from(rate != 1.0);
    (converted as u64)
        .checked_add(slack)
        .ok_or_else(|| Error::Protocol("Pair rate conversion overflows".to_string()))
}

fn convert_at_rate(amount: u64, rate: f64) -> Result<u64, Error> {
    if !(rate.is_finite() && rate > 0.0) {
        return Err(Error::Protocol(format!("Pair rate {rate} is not usable")));
    }
    let converted = ((amount as f64) * rate).floor();
    if !converted.is_finite() || converted > u64::MAX as f64 {
        return Err(Error::Protocol(
            "Pair rate conversion overflows".to_string(),
        ));
    }
    Ok(converted as u64)
}

/// Nominal block interval, for comparing timeouts that live on different
/// chains. Rough is fine: the cross-leg rule below is a sanity check on the
/// maker's choice of windows, not a consensus computation.
fn nominal_block_interval_secs(chain: Chain) -> u64 {
    match chain {
        Chain::Bitcoin(_) => 600,
        Chain::Liquid(_) => 60,
    }
}

/// A create response whose timeout is already mature, or within
/// `min_headroom_blocks` of a trusted `current_height`, is not one to pay or
/// fund: on the legs the maker refunds, its refund would be valid before or
/// soon after our claim, and a claim then reveals the preimage for nothing.
/// `current_height` must come from the chain client, not from the maker.
pub(super) fn ensure_timeout_headroom(
    what: &str,
    timeout_block_height: u32,
    current_height: u32,
    min_headroom_blocks: u32,
) -> Result<(), Error> {
    if timeout_block_height == 0 {
        return Err(Error::Protocol(format!(
            "{what} timeout block height must be positive"
        )));
    }
    let earliest_acceptable = current_height.saturating_add(min_headroom_blocks);
    if timeout_block_height <= earliest_acceptable {
        return Err(Error::Protocol(format!(
            "{what} timeout {timeout_block_height} leaves no headroom: current height {current_height} plus the required {min_headroom_blocks} blocks reaches it"
        )));
    }
    Ok(())
}

/// Chain-swap timing from the claimer's side: our claim leg (the server's
/// lock, which the server refunds at its timeout) needs headroom, and our own
/// lock must stay refundable only *after* the server's window has closed. If
/// the server's lock outlives ours, the maker can wait for our refund path
/// to open, see which way we go, and still claim or refund at leisure; it is
/// also simply not the protocol's shape, so the response is refused.
pub(super) fn ensure_chain_swap_timing(
    lockup_timeout: u32,
    lockup_chain: Chain,
    lockup_height: u32,
    claim_timeout: u32,
    claim_chain: Chain,
    claim_height: u32,
    min_claim_headroom_blocks: u32,
) -> Result<(), Error> {
    ensure_timeout_headroom(
        "Chain swap claim leg",
        claim_timeout,
        claim_height,
        min_claim_headroom_blocks,
    )?;
    // Our own refund path must not already be open; that is not a theft
    // risk for us, but a response shaped like that is not a live swap.
    ensure_timeout_headroom("Chain swap lockup leg", lockup_timeout, lockup_height, 0)?;
    // Nor may it open too late: a lockup the maker never matches is ours
    // again only at this timeout.
    timeout::validate_user_lockup_timeout(lockup_chain, lockup_timeout, lockup_height)?;
    let remaining = |timeout: u32, height: u32, chain: Chain| {
        u64::from(timeout - height) * nominal_block_interval_secs(chain)
    };
    let lockup_remaining = remaining(lockup_timeout, lockup_height, lockup_chain);
    let claim_remaining = remaining(claim_timeout, claim_height, claim_chain);
    if lockup_remaining <= claim_remaining {
        return Err(Error::Protocol(format!(
            "Chain swap lockup timeout (about {lockup_remaining}s away) does not outlast the claim leg timeout (about {claim_remaining}s away)"
        )));
    }
    Ok(())
}
