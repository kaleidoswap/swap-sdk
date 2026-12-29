//! The KaleidoSwap maker's `POST /v2/quote`.

use super::*;

/// The swap family a [`MakerQuoteRequest`] prices, as the KaleidoSwap
/// maker's `POST /v2/quote` names it.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub enum QuoteSwapType {
    Submarine,
    Reverse,
    Chain,
}

/// Body of the KaleidoSwap maker's `POST /v2/quote`: price one amount on a
/// pair. Exactly one of `from_amount` (what the taker sends) and `to_amount`
/// (what it receives) is set; build it with [`Self::from_amount`] or
/// [`Self::to_amount`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "typescript", ts(optional_fields = nullable))]
pub struct MakerQuoteRequest {
    pub swap_type: QuoteSwapType,
    /// The pair key, e.g. `"BTC@LN/BTC@L1"`.
    pub pair_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_amount: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_amount: Option<u64>,
}

/// The fee breakdown of a [`MakerQuoteResponse`], in the output asset's
/// smallest units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct MakerQuoteFees {
    pub protocol: u64,
    pub network: u64,
    /// The maker's service fee.
    pub swap: u64,
    /// The markup of the partner whose key the request carried; `0` without
    /// one.
    #[serde(default)]
    pub partner: u64,
    /// `protocol + network + swap + partner`.
    pub total: u64,
}

/// The KaleidoSwap maker's answer to a [`MakerQuoteRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
pub struct MakerQuoteResponse {
    pub pair_id: String,
    /// What the taker sends, in the input asset's smallest units.
    pub from_amount: u64,
    /// What the taker receives after fees, in the output asset's smallest
    /// units. Exactly the request's `to_amount` when it set one.
    pub to_amount: u64,
    /// `to_amount + fees.total`.
    pub gross_output: u64,
    pub fees: MakerQuoteFees,
    /// Output units per input unit, for display.
    pub rate: f64,
    /// The pair hash to pass back on the create as `pairHash`.
    pub hash: String,
    /// Unix seconds past which the quote is stale.
    pub valid_until: i64,
}

impl MakerQuoteRequest {
    /// Price sending `amount`, in the input asset's smallest units.
    pub fn from_amount(swap_type: QuoteSwapType, pair_id: impl Into<String>, amount: u64) -> Self {
        Self {
            swap_type,
            pair_id: pair_id.into(),
            from_amount: Some(amount),
            to_amount: None,
        }
    }

    /// Price receiving exactly `amount`, in the output asset's smallest
    /// units: the maker answers the smallest input that pays it out.
    pub fn to_amount(swap_type: QuoteSwapType, pair_id: impl Into<String>, amount: u64) -> Self {
        Self {
            swap_type,
            pair_id: pair_id.into(),
            from_amount: None,
            to_amount: Some(amount),
        }
    }

    pub(super) fn fixed_amount(&self) -> Result<u64, Error> {
        match (self.from_amount, self.to_amount) {
            (Some(amount), None) | (None, Some(amount)) if amount > 0 => Ok(amount),
            (Some(_), None) | (None, Some(_)) => {
                Err(Error::Protocol("Quote amount must be positive".to_string()))
            }
            _ => Err(Error::Protocol(
                "Quote request must set exactly one of fromAmount and toAmount".to_string(),
            )),
        }
    }
}

impl MakerQuoteResponse {
    /// Check the answer against `request`: same pair, the fixed amount came
    /// back unchanged, and the breakdown adds up.
    pub fn validate(&self, request: &MakerQuoteRequest) -> Result<(), Error> {
        request.fixed_amount()?;
        if self.pair_id != request.pair_id {
            return Err(Error::Protocol(format!(
                "Quote is for pair {}, requested {}",
                self.pair_id, request.pair_id
            )));
        }
        let (side, requested, quoted) = match (request.from_amount, request.to_amount) {
            (Some(from), _) => ("fromAmount", from, self.from_amount),
            (_, Some(to)) => ("toAmount", to, self.to_amount),
            (None, None) => unreachable!("checked by fixed_amount"),
        };
        if requested != quoted {
            return Err(Error::Protocol(format!(
                "Quote {side} mismatch: quoted {quoted}, requested {requested}"
            )));
        }
        let fees = &self.fees;
        let parts = [fees.protocol, fees.network, fees.swap, fees.partner]
            .into_iter()
            .try_fold(0u64, u64::checked_add);
        if parts != Some(fees.total) {
            return Err(Error::Protocol(format!(
                "Quote fees do not add up to their total {}",
                fees.total
            )));
        }
        if self.to_amount.checked_add(fees.total) != Some(self.gross_output) {
            return Err(Error::Protocol(format!(
                "Quote grossOutput {} is not toAmount {} plus fees {}",
                self.gross_output, self.to_amount, fees.total
            )));
        }
        if self.from_amount == 0 || self.to_amount == 0 {
            return Err(Error::Protocol("Quote prices a zero amount".to_string()));
        }
        Ok(())
    }
}

impl BoltzApiClientV2 {
    /// Price one amount on the KaleidoSwap maker's `POST /v2/quote`, either
    /// side fixed, and check the answer with [`MakerQuoteResponse::validate`].
    pub async fn post_quote(
        &self,
        request: &MakerQuoteRequest,
    ) -> Result<MakerQuoteResponse, Error> {
        request.fixed_amount()?;
        let response: MakerQuoteResponse = self.post_json("quote", request).await?;
        response.validate(request)?;
        Ok(response)
    }
}
