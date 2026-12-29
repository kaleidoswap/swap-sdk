//! Recovering a swap's `swapAuth` credential, and the cooperative refunds that

//! carry it.

use super::*;

const AUTH_RECOVERY_DOMAIN: &[u8] = b"kaleidoswap/swap-auth-recovery/v2\0";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SwapAuthRecoveryChallenge {
    pub(super) challenge: String,
    pub(super) expires_at: i64,
}

/// The longest one credential recovery waits on rate limits, well inside the
/// lifetime of a challenge.
const RECOVERY_WAIT_BUDGET: Duration = Duration::from_secs(60);

/// How long a `429` asks to wait. A browser may hide the header.
pub(super) fn recovery_retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    let secs = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok()?.trim().parse::<u64>().ok())
        .unwrap_or(10);
    Duration::from_secs(secs.max(1))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwapAuthRecoveryResponse {
    swap_auth: String,
}

pub(super) fn validate_recovery_swap_id(id: &str) -> Result<(), Error> {
    if id.len() != 26
        || !id
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
        || id.as_bytes()[0] > b'7'
    {
        return Err(Error::Protocol(
            "Recovery requires a canonical uppercase ULID swap ID".into(),
        ));
    }
    Ok(())
}

/// Canonical public API identity, derived solely from trusted configuration.
pub(crate) fn recovery_identity(base: &str) -> Option<String> {
    BoltzApiClientV2::validate_maker_url(base.to_owned())
        .ok()
        .map(|(base, _)| base)
}

pub(super) fn sign_auth_recovery_challenge(
    base: &str,
    id: &str,
    challenge: &SwapAuthRecoveryChallenge,
    keys: &secp256k1::Keypair,
) -> Result<String, Error> {
    use bitcoin::hashes::{Hash, HashEngine};
    validate_recovery_swap_id(id)?;
    let invalid = || Error::Protocol("Invalid swap-auth recovery challenge".into());
    if challenge.challenge.len() != 144 {
        return Err(invalid());
    }
    let mut bytes = [0u8; 72];
    hex::decode_to_slice(&challenge.challenge, &mut bytes).map_err(|_| invalid())?;
    let expiry = i64::from_be_bytes(bytes[..8].try_into().map_err(|_| invalid())?);
    if expiry != challenge.expires_at || expiry <= 0 {
        return Err(invalid());
    }
    let mut engine = sha256::Hash::engine();
    let identity = recovery_identity(base).ok_or_else(invalid)?;
    engine.input(AUTH_RECOVERY_DOMAIN);
    engine.input(identity.as_bytes());
    engine.input(&[0]);
    engine.input(id.as_bytes());
    engine.input(&bytes);
    let message =
        secp256k1::Message::from_digest(sha256::Hash::from_engine(engine).to_byte_array());
    Ok(secp256k1::Secp256k1::new()
        .sign_schnorr_no_aux_rand(&message, keys)
        .to_string())
}

impl BoltzApiClientV2 {
    /// Request a cooperative refund signature with the per-swap taker credential.
    pub async fn get_submarine_partial_sig_with_swap_auth(
        &self,
        id: &String,
        input_index: usize,
        pub_nonce: &musig::PublicNonce,
        refund_tx_hex: &String,
        swap_auth: Option<&str>,
    ) -> Result<PartialSig, Error> {
        let data = json!(
            {
                "pubNonce": pub_nonce.serialize().to_lower_hex_string(),
                "transaction": refund_tx_hex,
                "index": input_index
            }
        );

        let endpoint = format!("swap/submarine/{id}/refund");
        self.post_json_with_swap_auth(&endpoint, data, swap_auth)
            .await
    }

    /// Request a cooperative refund signature with the per-swap taker credential.
    pub async fn get_chain_partial_sig_with_swap_auth(
        &self,
        id: &String,
        input_index: usize,
        pub_nonce: &musig::PublicNonce,
        refund_tx_hex: &String,
        swap_auth: Option<&str>,
    ) -> Result<PartialSig, Error> {
        let data = json!(
            {
                "pubNonce": pub_nonce.serialize().to_lower_hex_string(),
                "transaction": refund_tx_hex,
                "index": input_index
            }
        );

        let endpoint = format!("swap/chain/{id}/refund");
        self.post_json_with_swap_auth(&endpoint, data, swap_auth)
            .await
    }

    /// Recover the existing credential after restoring a swap from the wallet seed.
    /// `keys` must be a taker refund key (submarine/chain) or claim key (reverse/chain).
    /// This signs a domain-separated recovery challenge, never an arbitrary digest.
    ///
    /// Makers limit how often credentials are recovered. A `429` is waited out
    /// and the same request sent again, for up to a minute in total, so several
    /// recoveries in a row take a while; past that the `429` is returned.
    pub async fn recover_swap_auth(
        &self,
        swap_id: &str,
        keys: &secp256k1::Keypair,
    ) -> Result<String, Error> {
        validate_recovery_swap_id(swap_id)?;
        let mut wait_budget = RECOVERY_WAIT_BUDGET;
        let challenge: SwapAuthRecoveryChallenge = self
            .post_recovery(
                &format!("swap/{swap_id}/auth/challenge"),
                &json!({}),
                &mut wait_budget,
            )
            .await?;
        let signature = sign_auth_recovery_challenge(&self.base_url, swap_id, &challenge, keys)?;
        let response: SwapAuthRecoveryResponse = self
            .post_recovery(
                &format!("swap/{swap_id}/auth/recover"),
                &json!({ "challenge": challenge.challenge, "signature": signature }),
                &mut wait_budget,
            )
            .await?;
        Ok(response.swap_auth)
    }

    /// POST a recovery request, sending the same body again after a `429`: a
    /// rate-limited proof is still unused, and a new challenge would spend the
    /// allowance the proof needs.
    async fn post_recovery<T: DeserializeOwned>(
        &self,
        end_point: &str,
        body: &Value,
        wait_budget: &mut Duration,
    ) -> Result<T, Error> {
        loop {
            let response = self.post_response(end_point, body, None).await?;
            if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Self::parse_json_response(response);
            }
            let wait = recovery_retry_after(response.headers());
            let Some(left) = wait_budget.checked_sub(wait) else {
                return Self::parse_json_response(response);
            };
            *wait_budget = left;
            crate::util::sleep(wait).await;
        }
    }
}
