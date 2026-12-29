//! The RGB lock hand-over and cooperative refund routes.

use super::*;

impl BoltzApiClientV2 {
    /// Authenticated, proof-carrying RGB request to the submarine refund endpoint.
    pub async fn get_rgb_refund_partial_sig(
        &self,
        id: &str,
        request: &crate::swaps::rgb::RgbCooperativeRefundRequest,
        swap_auth: &str,
    ) -> Result<crate::swaps::rgb::RgbCooperativeRefundResponse, Error> {
        if swap_auth.is_empty() {
            return Err(Error::Protocol(
                "RGB cooperative refund requires swapAuth".into(),
            ));
        }
        self.post_json_with_swap_auth(
            &format!("swap/submarine/{id}/refund"),
            serde_json::to_value(request)?,
            Some(swap_auth),
        )
        .await
    }

    /// Hand the maker a submarine's RGB lock consignment:
    /// `POST /v2/swap/submarine/{id}/rgb-lock`.
    ///
    /// The taker's rgb-lib `send` locks with no transport endpoint, so the
    /// consignment reaches no proxy; this is how the maker gets it. The maker
    /// accepts it once the lock has `minConfirmations`. Posting again replaces
    /// an earlier consignment while the lock is unverified, so a taker whose
    /// consignment rgb-lib refused can post another until the pay deadline. A
    /// `409 rgb_lock_closed` means the lock is already verified, or refused for
    /// good.
    pub async fn post_submarine_rgb_lock(
        &self,
        id: &str,
        lock: &crate::swaps::rgb::RgbLockConsignment,
        swap_auth: &str,
    ) -> Result<(), Error> {
        if swap_auth.is_empty() {
            return Err(Error::Protocol(
                "RGB lock hand-over requires swapAuth".into(),
            ));
        }
        let response = self
            .post_response(
                &format!("swap/submarine/{id}/rgb-lock"),
                serde_json::to_value(lock)?,
                Some(swap_auth),
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::HTTPStatusNotSuccess(
                status,
                Self::parse_value(response.into_text()),
            ));
        }
        Ok(())
    }

    /// The maker's RGB lock consignment of a reverse swap:
    /// `GET /v2/swap/reverse/{id}/rgb-lock`.
    ///
    /// Available once the maker has sent its lock; a `404 rgb_lock_not_found`
    /// before that. Check `txid` and `vout` against the lock output, then
    /// accept the consignment with rgb-lib's `accept_htlc_consignment`.
    pub async fn get_reverse_rgb_lock(
        &self,
        id: &str,
        swap_auth: &str,
    ) -> Result<crate::swaps::rgb::RgbLockConsignment, Error> {
        if swap_auth.is_empty() {
            return Err(Error::Protocol(
                "RGB lock hand-over requires swapAuth".into(),
            ));
        }
        let response = self
            .get_response_at(
                format!("{}/swap/reverse/{id}/rgb-lock", self.base_url),
                Some(swap_auth),
            )
            .await?;
        Self::parse_json_response(response)
    }
}
