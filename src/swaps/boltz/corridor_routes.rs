//! The Arkade Intents corridor (`/v1`).
//!

//! A sibling of the `/v2` routes above, not a child: `POST /v1/swap` and

//! `GET /v1/rfq/{id}` hang off the maker's origin. Everything a `/v2`

//! request carries rides along — the partner key (the maker

//! attributes `/v1/swap` exactly like `/v2/swap/*`), the timeout, the

//! redirect guard — because the origin is the same one the key is bound to.

use super::*;

impl BoltzApiClientV2 {
    /// The origin the corridor hangs off, derived from this client's `/v2`
    /// base. See [`corridor::corridor_root_from_maker_url`].
    pub fn corridor_root(&self) -> Result<String, Error> {
        corridor::corridor_root_from_maker_url(&self.base_url)
    }

    /// Fetch the signed discovery card from the sibling `GET /v1/card` route.
    /// `None` means the maker has no live card (HTTP 404). Other HTTP, transport
    /// and decoding failures remain errors. This does not verify the signature.
    pub async fn corridor_card(&self) -> Result<Option<corridor::CorridorCard>, Error> {
        self.corridor_card_raw()
            .await?
            .map(|body| serde_json::from_str(&body).map_err(|e| Error::Protocol(e.to_string())))
            .transpose()
    }

    /// Fetch the unverified v0 card as exact response text, preserving unknown
    /// fields and order for signature verification. 404 means no live card.
    /// The signing preimage is SHA256 of compact ordered JSON without `sig`,
    /// using the maker's serialization (not the entire response or a typed DTO).
    /// A verifier must preserve all fields, numeric precision and member order.
    pub async fn corridor_card_raw(&self) -> Result<Option<String>, Error> {
        let response = self
            .get_response_at(format!("{}/v1/card", self.corridor_root()?), None)
            .await?;
        let status = response.status();
        let body = response.into_text();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let card: corridor::CorridorCard = Self::json_from_body(status, body.clone())?;
        if card.version != corridor::CORRIDOR_CARD_VERSION {
            return Err(Error::Protocol(format!(
                "unsupported corridor card version: {}",
                card.version
            )));
        }
        Ok(Some(body))
    }

    /// `POST /v1/swap` — ask the maker for a binding quote.
    ///
    /// A refusal is a `200` carrying `rfq_refusal`, so it comes back as
    /// [`corridor::RfqAnswer::Refusal`] rather than an error: the maker
    /// decided, and the reason is the whole answer. Only a transport failure
    /// or a body that is neither a quote nor a refusal is an [`Error`]. Before
    /// returning, the answer is verified against the request id, version and
    /// pair; Lightning-send quotes are also bound to the requested invoice and
    /// required covenant fields.
    ///
    /// Prefer [`Self::quote_lightning_send`] / [`Self::quote_lightning_receive`],
    /// which build the envelope; this takes one already built.
    pub async fn request_rfq(
        &self,
        request: &corridor::RfqRequest,
    ) -> Result<corridor::RfqAnswer, Error> {
        let url = format!("{}/v1/swap", self.corridor_root()?);
        let response = self
            .request_response(Method::POST, url, request, None)
            .await?;
        let answer: corridor::RfqAnswer = Self::parse_json_response(response)?;
        answer.verify_against_request(request)?;
        Ok(answer)
    }

    /// Quote `arkade:BTC->lightning:BTC`: the trader will fund an Arkade
    /// lockup for the maker to pay its invoice from.
    ///
    /// The returned answer has already been checked against the request,
    /// including the invoice's payment hash and exact amount. Run
    /// [`corridor::RfqQuote::assert_fundable`] immediately before funding, and
    /// derive the covenant from the quote's binding fields to compare against
    /// `profile.lockup_address` — funding is the acceptance, and a wrong
    /// address is money behind a tree the maker will never claim.
    pub async fn quote_lightning_send(
        &self,
        request: &corridor::LightningSendRequest,
    ) -> Result<corridor::RfqAnswer, Error> {
        self.request_rfq(&corridor::RfqRequest::from(request)).await
    }

    /// Quote `lightning:BTC->arkade:BTC`: the maker will mint a hold invoice
    /// and lock on Arkade once it is paid, for the trader to claim.
    ///
    /// Before handing `profile.invoice` to a payer, run
    /// [`corridor::RfqQuote::verify_receive_invoice`] against the trader's
    /// own payment hash and then [`corridor::RfqQuote::assert_receivable`]
    /// — the invoice is the maker's, and nothing else checks it.
    pub async fn quote_lightning_receive(
        &self,
        request: &corridor::LightningReceiveRequest,
    ) -> Result<corridor::RfqAnswer, Error> {
        self.request_rfq(&corridor::RfqRequest::from(request)).await
    }

    /// `GET /v1/rfq/{rfq_id}` — where a quoted swap stands.
    ///
    /// `Ok(None)` for an id the maker never issued (a `404`), which is an
    /// answer and not a fault: a status client polls with the id it holds,
    /// and "no such rfq" is what it needs to hear about a stale one. Poll
    /// until [`corridor::RfqState::is_terminal`].
    pub async fn rfq_status(&self, rfq_id: &str) -> Result<Option<corridor::RfqStatus>, Error> {
        let url = format!("{}/v1/rfq/{rfq_id}", self.corridor_root()?);
        let response = self.get_response_at(url, None).await?;
        match Self::parse_json_response::<corridor::RfqStatus>(response) {
            Ok(status) => Ok(Some(status)),
            Err(Error::HTTPStatusNotSuccess(status, _))
                if status == reqwest::StatusCode::NOT_FOUND =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}
