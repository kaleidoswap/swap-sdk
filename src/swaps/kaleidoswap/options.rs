//! How an instance is built, and its fee policy.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::network::Network;
use crate::partner::ApiKey;

use super::errors::{SwapError, SwapErrorCode};
use super::signer::SwapSigner;
use super::store::SwapStore;

pub struct KaleidoSwapOptions {
    pub network: Network,
    pub store: Arc<dyn SwapStore>,
    pub signer: Arc<dyn SwapSigner>,
    /// The maker's `/v2` base URL. Must use HTTPS, except for a loopback HTTP
    /// development endpoint. Defaults per network exactly as
    /// [`BoltzApiClientV2::default`](crate::boltz::BoltzApiClientV2::default) does.
    pub maker_url: Option<String>,
    /// The partner's `kld_` key, a public identifier to build into the app.
    /// Sent to the maker, and only to the maker, on every pair-card read and
    /// every create, so quotes are priced from the partner's own card — the
    /// partner fee shows as [`Fees::partner`](super::quote::Fees::partner) — and the swaps are attributed
    /// to the partner. `None` quotes the public price and attributes nothing.
    pub api_key: Option<ApiKey>,
    pub bitcoin_esplora_url: Option<String>,
    pub liquid_esplora_url: Option<String>,
    /// How often a swap in flight is asked for its status. Default 2 s.
    pub poll_interval: Option<Duration>,
    /// A fixed fee rate for the claims and refunds this layer signs, on
    /// either chain. When set, no estimate is read; the rate is raised to the
    /// floor of the chain a spend is on and held to the same caps as an
    /// estimate. A rate below the lower of the two floors is refused.
    /// Default: estimated, see [`FeePolicy`].
    pub fee_sat_per_vb: Option<f64>,
    /// How claims and refunds are priced when `fee_sat_per_vb` is not set.
    pub fee_policy: Option<FeePolicy>,
    /// How long a quote may be held before `start` refuses it. Pair terms are
    /// bound by hash, so this guards staleness, not price. Default 10 minutes.
    pub quote_ttl: Option<Duration>,
    /// Timeout of every request to the maker. Default 30 s.
    pub maker_timeout: Option<Duration>,
    /// Blocks a reverse swap's lockup must have left before its timeout for
    /// `start` to hand out the invoice. Default: twice the claim path's
    /// safety margin, 12 on Bitcoin and 120 on Liquid.
    pub reverse_timeout_headroom: Option<ReverseTimeoutHeadroom>,
}

/// Per-chain overrides of the headroom `start` requires of a reverse swap's
/// lockup timeout, in blocks. A chain left `None` keeps its default. A value
/// below one and a half times the claim path's safety margin
/// ([`crate::swaps::ClaimPolicy`]: 6 on Bitcoin, 60 on Liquid), so 9 and 90, is
/// raised to it: the claim path refuses a claim within the margin of the
/// timeout, and the lockup needs time to confirm before that.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReverseTimeoutHeadroom {
    pub bitcoin_blocks: Option<u32>,
    pub liquid_blocks: Option<u32>,
}

/// How the claims and refunds this layer signs are priced. Every field left
/// `None` keeps its default.
///
/// The rate is read from the chain client's `GET /fee-estimates` when the
/// spend is about to be signed, for `target_blocks`, and held between the
/// chain's floor and ceiling. A chain client that answers with no usable
/// estimate (a regtest Esplora answers `{}`) gets the floor. One that cannot
/// be read signs nothing: the spend fails with `ChainUnreachable` and is
/// tried again on the next tick, since the broadcast goes through the same
/// chain client.
///
/// Before a claim or refund is built, its fee at that rate is checked
/// against the lockup it spends: over `max_fee_percent` the spend fails with
/// `FeeTooHigh` and is tried again on the next tick. For a claim this check
/// runs before anything that could hand the preimage to the maker. The cap
/// prices a spend at the larger of the sizes it can have, so a spend that
/// takes the script path is covered.
///
/// A claim already under way, which may have handed the preimage out, is
/// always signed: at the higher of the rate it was last signed at and the
/// current estimate (the recorded rate if no estimate can be read,
/// the ceiling if none was recorded), held under 50% of the lockup, or
/// `max_fee_percent` if higher, and never below the floor. On Bitcoin, an
/// unconfirmed claim is replaced under the same limit once the estimate
/// rises over 10% above its rate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeePolicy {
    /// The confirmation target the estimate is read for, in blocks. An
    /// Esplora answers a fixed set of targets; the nearest one at or below
    /// this is used, the smallest it has when none is. Default 2.
    pub target_blocks: Option<u32>,
    /// The lowest rate signed on Bitcoin, in sat/vB. Default 1.
    pub bitcoin_min_sat_per_vb: Option<f64>,
    /// The highest rate signed on Bitcoin, in sat/vB. Default 500.
    pub bitcoin_max_sat_per_vb: Option<f64>,
    /// The lowest rate signed on Liquid, in sat/vB. Default 0.1.
    pub liquid_min_sat_per_vb: Option<f64>,
    /// The highest rate signed on Liquid, in sat/vB. Default 1.
    pub liquid_max_sat_per_vb: Option<f64>,
    /// The largest share of the lockup amount a claim or refund may pay in
    /// fees, in percent, at the largest size such a spend can have.
    /// Default 10.
    pub max_fee_percent: Option<f64>,
}

/// [`FeePolicy`] and the fixed rate, checked and with defaults filled in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct FeeRules {
    pub(super) fixed: Option<f64>,
    target_blocks: u32,
    bitcoin: (f64, f64),
    liquid: (f64, f64),
    pub(super) max_fee_percent: f64,
}

impl FeeRules {
    pub(super) fn new(fixed: Option<f64>, policy: Option<FeePolicy>) -> Result<Self, SwapError> {
        let policy = policy.unwrap_or_default();
        let invalid = |message: String| SwapError::new(SwapErrorCode::InvalidAmount, message);
        let rate = |name: &str, value: Option<f64>, default: f64| match value {
            None => Ok(default),
            Some(r) if r.is_finite() && r > 0.0 => Ok(r),
            Some(r) => Err(invalid(format!(
                "{name} must be positive and finite, not {r}"
            ))),
        };
        let bounds = |chain: &str, min, max, defaults: (f64, f64)| {
            let min = rate(&format!("{chain}MinSatPerVb"), min, defaults.0)?;
            let max = rate(&format!("{chain}MaxSatPerVb"), max, defaults.1)?;
            if min > max {
                return Err(invalid(format!(
                    "{chain}MinSatPerVb ({min}) is above {chain}MaxSatPerVb ({max})"
                )));
            }
            Ok((min, max))
        };
        let target_blocks = match policy.target_blocks {
            Some(0) => return Err(invalid("targetBlocks must be at least 1".into())),
            target => target.unwrap_or(2),
        };
        let max_fee_percent = rate("maxFeePercent", policy.max_fee_percent, 10.0)?;
        if max_fee_percent > 100.0 {
            return Err(invalid(format!(
                "maxFeePercent must be at most 100, not {max_fee_percent}"
            )));
        }
        let bitcoin = bounds(
            "bitcoin",
            policy.bitcoin_min_sat_per_vb,
            policy.bitcoin_max_sat_per_vb,
            (1.0, 500.0),
        )?;
        let liquid = bounds(
            "liquid",
            policy.liquid_min_sat_per_vb,
            policy.liquid_max_sat_per_vb,
            (0.1, 1.0),
        )?;
        let fixed = match fixed {
            Some(r) => {
                let r = rate("feeSatPerVb", Some(r), r)?;
                let floor = bitcoin.0.min(liquid.0);
                if r < floor {
                    return Err(invalid(format!(
                        "feeSatPerVb ({r}) is below the lowest floor of the two chains ({floor})"
                    )));
                }
                Some(r)
            }
            None => None,
        };
        Ok(Self {
            fixed,
            target_blocks,
            bitcoin,
            liquid,
            max_fee_percent,
        })
    }

    /// The chain's floor and ceiling.
    pub(super) fn bounds(&self, liquid: bool) -> (f64, f64) {
        if liquid {
            self.liquid
        } else {
            self.bitcoin
        }
    }

    /// The rate for a spend on `liquid` or Bitcoin from the chain's
    /// estimates: the target's, or the nearest below it, held between the
    /// chain's floor and ceiling. No estimate at all gives the floor.
    pub(super) fn rate_from(&self, estimates: &BTreeMap<u32, f64>, liquid: bool) -> f64 {
        let (min, max) = self.bounds(liquid);
        estimates
            .range(..=self.target_blocks)
            .next_back()
            .or_else(|| estimates.iter().next())
            .map(|(_, rate)| *rate)
            .filter(|rate| rate.is_finite())
            .unwrap_or(min)
            .clamp(min, max)
    }
}
