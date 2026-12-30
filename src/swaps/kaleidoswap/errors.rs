//! What the high-level layer answers when it cannot do what was asked.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SwapErrorCode {
    InvalidAmount,
    AmountOutOfLimits,
    PairUnavailable,
    QuoteExpired,
    WrongNetworkAddress,
    InvalidDestination,
    RefundAddressRequired,
    LockupMismatch,
    MakerUnreachable,
    MakerRejected,
    SwapExpired,
    SwapFailed,
    SwapNotFound,
    StoreFailed,
    Aborted,
    ChainUnreachable,
    /// The BOLT11 a swap to Lightning would pay has expired.
    InvoiceExpired,
    /// A claim or refund would pay more of the lockup in fees than
    /// [`FeePolicy::max_fee_percent`](super::options::FeePolicy::max_fee_percent) allows. Nothing was signed; the spend
    /// is tried again on the next tick.
    FeeTooHigh,
}

/// Every failure crosses this boundary coded; the engine's errors are mapped here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapError {
    pub code: SwapErrorCode,
    pub message: String,
    pub swap_id: Option<String>,
}

impl SwapError {
    pub fn new(code: SwapErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            swap_id: None,
        }
    }

    pub fn for_swap(code: SwapErrorCode, message: impl Into<String>, swap_id: &str) -> Self {
        Self {
            code,
            message: message.into(),
            swap_id: Some(swap_id.to_string()),
        }
    }

    /// The engine's error onto a code. A 4xx from the maker is a rejection,
    /// anything else on the HTTP path is unreachability.
    pub fn from_core(error: Error, swap_id: Option<&str>) -> Self {
        if let Error::Signer(signer) = error {
            let SwapError {
                code,
                message,
                swap_id: own_id,
            } = *signer;
            return Self {
                code,
                message: format!("signer: {message}"),
                swap_id: swap_id.map(str::to_string).or(own_id),
            };
        }
        let code = match &error {
            Error::HTTPStatusNotSuccess(status, _) if status.is_client_error() => {
                SwapErrorCode::MakerRejected
            }
            Error::HTTPStatusNotSuccess(..)
            | Error::HTTP(_)
            | Error::HTTPResponseBodyInvalid(..) => SwapErrorCode::MakerUnreachable,
            _ => SwapErrorCode::SwapFailed,
        };
        Self {
            code,
            message: format!("{error:?}"),
            swap_id: swap_id.map(str::to_string),
        }
    }
}

impl fmt::Display for SwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.swap_id {
            Some(id) => write!(f, "{:?} ({id}): {}", self.code, self.message),
            None => write!(f, "{:?}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for SwapError {}
