//! Create a swap and check the maker's answer, in one call.
//!
//! The `post_*_req` methods of [`BoltzApiClientV2`] only send a request. The
//! `create_*_swap` methods here are what an application should call: they
//! refuse an unusable request before anything is sent, so it cannot leave a
//! swap behind on the maker, and they return a response only once it matches
//! the request, the caller's asset pins and the accepted pair card. Both
//! binding crates create swaps through them.

use std::future::Future;

use crate::error::Error;
use crate::network::{BitcoinChain, Chain, Currency};
use crate::swaps::boltz::{
    BoltzApiClientV2, CreateChainRequest, CreateChainResponse, CreateReverseRequest,
    CreateReverseResponse, CreateSubmarineRequest, CreateSubmarineResponse,
};
use crate::swaps::liquid::LiquidAssetContext;
use crate::swaps::rgb::DEFAULT_MAX_SUBMARINE_HTLC_SAT;
use crate::util::secrets::Preimage;

/// What the caller trusts about a swap's assets. Local only: none of it is
/// sent to the maker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreatePins {
    /// The L-USDT asset the swap must carry. Liquid mainnet defaults to the
    /// canonical USDt and refuses any other value; testnet and regtest require
    /// it. Ignored unless a side is `L-USDT`.
    pub lusdt_asset_id: Option<String>,
    /// The RGB contract the swap must carry. Required when a side is
    /// `USDT-RGB`, ignored otherwise.
    pub rgb_contract_id: Option<String>,
    /// The most sats a `USDT-RGB` submarine swap may ask the caller to lock
    /// beside the RGB allocation. Defaults to
    /// [`DEFAULT_MAX_SUBMARINE_HTLC_SAT`].
    pub rgb_max_htlc_sat: Option<u64>,
}

/// Both sides of a swap: the chains the caller named and the currencies the
/// request names on them.
#[derive(Debug, Clone, Copy)]
struct Route {
    from: Chain,
    to: Chain,
    from_currency: Currency,
    to_currency: Currency,
}

impl Route {
    fn new(from: Chain, to: Chain, from_symbol: &str, to_symbol: &str) -> Result<Self, Error> {
        Ok(Self {
            from,
            to,
            from_currency: from.resolve_currency(Some(from_symbol.parse()?))?,
            to_currency: to.resolve_currency(Some(to_symbol.parse()?))?,
        })
    }

    fn has(&self, currency: Currency) -> bool {
        self.from_currency == currency || self.to_currency == currency
    }

    /// The pinned RGB contract and the chain it is on, or `None` when neither
    /// side is `USDT-RGB`. `rgb_side` is the side the direction puts it on:
    /// `from` for a submarine swap, `to` for a reverse one.
    fn rgb_pin<'a>(
        &self,
        rgb_side: Chain,
        direction: (Currency, Currency),
        pins: &'a CreatePins,
    ) -> Result<Option<(BitcoinChain, &'a str)>, Error> {
        if !self.has(Currency::UsdtRgb) {
            return Ok(None);
        }
        if (self.from_currency, self.to_currency) != direction {
            return Err(Error::InvalidArgument(
                "Unsupported USDT-RGB swap direction".into(),
            ));
        }
        let Chain::Bitcoin(chain) = rgb_side else {
            return Err(Error::InvalidArgument(
                "USDT-RGB is a Bitcoin asset, not a Liquid one".into(),
            ));
        };
        match pins.rgb_contract_id.as_deref() {
            Some(id) if !id.trim().is_empty() => Ok(Some((chain, id))),
            _ => Err(Error::InvalidArgument(
                "USDT-RGB swaps require rgb_contract_id before creation".into(),
            )),
        }
    }

    /// The trusted L-USDT context, or `None` when neither side is `L-USDT`.
    ///
    /// The pin resolves before `pair_card` is awaited, so a missing one
    /// reaches no maker; the card is then only cross-checked against it.
    async fn lusdt_context(
        &self,
        pins: &CreatePins,
        pair_card: impl Future<Output = Result<Option<LiquidAssetContext>, Error>>,
    ) -> Result<Option<LiquidAssetContext>, Error> {
        let trusted = LiquidAssetContext::trusted_lusdt_for_swap(
            self.from,
            self.to,
            self.from_currency,
            self.to_currency,
            pins.lusdt_asset_id.as_deref(),
        )?;
        match trusted {
            Some(trusted) => Ok(Some(trusted.cross_check_pair_card(pair_card.await?)?)),
            None => Ok(None),
        }
    }
}

impl BoltzApiClientV2 {
    /// Create a submarine swap (on-chain to Lightning) and check the maker's
    /// answer before returning it. `from` and `to` are the chains of the
    /// request's two sides.
    ///
    /// A `pair_hash` in the request binds the response to that card, which this
    /// client has to have fetched before; one it does not know is refused
    /// before anything is sent. See [`Self::retained_submarine_pair`].
    pub async fn create_submarine_swap(
        &self,
        request: &CreateSubmarineRequest,
        from: Chain,
        to: Chain,
        pins: &CreatePins,
    ) -> Result<CreateSubmarineResponse, Error> {
        let route = Route::new(from, to, &request.from, &request.to)?;
        let rgb_pin = route.rgb_pin(from, (Currency::UsdtRgb, Currency::Btc), pins)?;
        // Before any I/O: the hash alone cannot recreate the card's terms.
        let accepted_pair =
            self.retained_submarine_pair(&request.from, &request.to, request.pair_hash.as_deref())?;
        let asset_context = route
            .lusdt_context(
                pins,
                self.get_submarine_pair_asset_context(route.from_currency, route.to_currency),
            )
            .await?;
        let response = self.post_swap_req(request).await?;
        match rgb_pin {
            Some((chain, contract_id)) => response.validate_rgb_with_max_htlc_sat(
                &request.invoice,
                &request.refund_public_key,
                chain,
                contract_id,
                pins.rgb_max_htlc_sat
                    .unwrap_or(DEFAULT_MAX_SUBMARINE_HTLC_SAT),
            )?,
            None => response.validate_with_currency_and_asset_context(
                &request.invoice,
                &request.refund_public_key,
                from,
                Some(route.from_currency),
                asset_context,
            )?,
        }
        response.validate_amounts(&request.invoice, accepted_pair.as_ref())?;
        Ok(response)
    }

    /// Create a reverse swap (Lightning to on-chain) and check the maker's
    /// answer before returning it. See [`Self::create_submarine_swap`].
    ///
    /// The payment hash the response is checked against is the request's
    /// `preimage_hash` or, for a request that carries one, its `invoice`'s.
    pub async fn create_reverse_swap(
        &self,
        request: &CreateReverseRequest,
        from: Chain,
        to: Chain,
        pins: &CreatePins,
    ) -> Result<CreateReverseResponse, Error> {
        let route = Route::new(from, to, &request.from, &request.to)?;
        let rgb_pin = route.rgb_pin(to, (Currency::Btc, Currency::UsdtRgb), pins)?;
        // An invoice carries its own amount; without one the request has to.
        let amounts = [request.invoice_amount, request.onchain_amount]
            .iter()
            .flatten()
            .count();
        if amounts > 1 || (amounts == 0 && request.invoice.is_none()) {
            return Err(Error::InvalidArgument(
                "set exactly one of invoice_amount and onchain_amount".into(),
            ));
        }
        if request.onchain_amount.is_some() && request.pair_hash.is_none() {
            return Err(Error::InvalidArgument(
                "onchain_amount needs pair_hash: the accepted card bounds the invoice".into(),
            ));
        }
        let preimage = match (&request.preimage_hash, &request.invoice) {
            (Some(hash), _) => Preimage::from_sha256_str(&hash.to_string())?,
            (None, Some(invoice)) => Preimage::from_invoice_str(invoice)?,
            (None, None) => {
                return Err(Error::InvalidArgument(
                    "reverse swap request needs preimage_hash or invoice".into(),
                ))
            }
        };
        // Before any I/O: the hash alone cannot recreate the card's terms.
        let accepted_pair =
            self.retained_reverse_pair(&request.from, &request.to, request.pair_hash.as_deref())?;
        let asset_context = route
            .lusdt_context(
                pins,
                self.get_reverse_pair_asset_context(route.from_currency, route.to_currency),
            )
            .await?;
        let response = self.post_reverse_req(request.clone()).await?;
        match rgb_pin {
            Some((chain, contract_id)) => {
                response.validate_rgb(&preimage, &request.claim_public_key, chain, contract_id)?
            }
            None => response.validate_with_source_and_asset_context(
                &preimage,
                &request.claim_public_key,
                from,
                to,
                Some(route.to_currency),
                asset_context,
            )?,
        }
        response.validate_amounts(request, accepted_pair.as_ref())?;
        Ok(response)
    }

    /// Create a chain swap (on-chain to on-chain) and check the maker's answer
    /// before returning it. See [`Self::create_submarine_swap`].
    ///
    /// The request has to carry both public keys: they are what the returned
    /// scripts are checked against.
    pub async fn create_chain_swap(
        &self,
        request: &CreateChainRequest,
        from: Chain,
        to: Chain,
        pins: &CreatePins,
    ) -> Result<CreateChainResponse, Error> {
        let (Some(claim_public_key), Some(refund_public_key)) =
            (request.claim_public_key, request.refund_public_key)
        else {
            return Err(Error::InvalidArgument(
                "chain swap request needs claim_public_key and refund_public_key".into(),
            ));
        };
        let route = Route::new(from, to, &request.from, &request.to)?;
        if route.has(Currency::UsdtRgb) {
            return Err(Error::InvalidArgument(
                "USDT-RGB chain swaps are unsupported".into(),
            ));
        }
        // Before any I/O: the hash alone cannot recreate the card's terms.
        let accepted_pair =
            self.retained_chain_pair(&request.from, &request.to, request.pair_hash.as_deref())?;
        let asset_context = route
            .lusdt_context(
                pins,
                self.get_chain_pair_asset_context(route.from_currency, route.to_currency),
            )
            .await?;
        let (from_asset_context, to_asset_context) = if route.from_currency == Currency::LUsdt {
            (asset_context, None)
        } else {
            (None, asset_context)
        };
        let response = self.post_chain_req(request.clone()).await?;
        response.validate_with_currency_and_asset_context(
            &claim_public_key,
            &refund_public_key,
            from,
            to,
            &request.preimage_hash,
            Some(route.from_currency),
            Some(route.to_currency),
            from_asset_context,
            to_asset_context,
        )?;
        response.validate_amounts(request, accepted_pair.as_ref())?;
        Ok(response)
    }
}

#[cfg(test)]
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod tests {
    use super::*;
    use crate::network::LiquidChain;
    use serde_json::{json, Value};
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    const BTC: Chain = Chain::Bitcoin(BitcoinChain::BitcoinRegtest);
    const LIQUID: Chain = Chain::Liquid(LiquidChain::LiquidRegtest);

    fn wire() -> Value {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/lusdt-v1/wire-contract.json"
        ))
        .unwrap()
    }

    /// The requests a stub maker received, as (method, body).
    type Seen = Mutex<Vec<(String, Value)>>;

    /// A maker that answers every GET with `cards` and every POST with
    /// `reply`, and records each request.
    fn maker(cards: Value, reply: Value) -> (BoltzApiClientV2, Arc<Seen>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v2", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let (method, body) = loop {
                    let n = stream.read(&mut buf).unwrap();
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw);
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map_or(0, |(_, value)| value.trim().parse().unwrap());
                        if body.len() >= length {
                            let method = head.split(' ').next().unwrap().to_string();
                            break (method, serde_json::from_str(body).unwrap_or(Value::Null));
                        }
                    }
                    assert!(n > 0, "the client hung up mid-request");
                };
                let answer = if method == "GET" { &cards } else { &reply }.to_string();
                log.lock().unwrap().push((method, body));
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
        });
        (BoltzApiClientV2::new(url, None).unwrap(), seen)
    }

    fn methods(seen: &Seen) -> Vec<String> {
        seen.lock().unwrap().iter().map(|r| r.0.clone()).collect()
    }

    fn reverse_request(edit: impl FnOnce(&mut Value)) -> CreateReverseRequest {
        let mut request = wire()["create"]["reverse"]["request"].clone();
        edit(&mut request);
        serde_json::from_value(request).unwrap()
    }

    fn lusdt_pin() -> CreatePins {
        CreatePins {
            lusdt_asset_id: Some(wire()["assets"]["lusdt"].as_str().unwrap().into()),
            ..CreatePins::default()
        }
    }

    #[macros::async_test]
    async fn a_matching_answer_is_returned_and_the_pins_stay_local() {
        let wire = wire();
        let (client, seen) = maker(
            wire["pairResponses"]["reverse"].clone(),
            wire["create"]["reverse"]["response"].clone(),
        );
        let request = reverse_request(|r| {
            r.as_object_mut().unwrap().remove("pairHash");
            r["claimFeeOutput"] = json!(true);
        });
        let response = client
            .create_reverse_swap(&request, BTC, LIQUID, &lusdt_pin())
            .await
            .unwrap();
        assert_eq!(response.id, "reverse-lusdt-v1");
        assert_eq!(methods(&seen), ["GET", "POST"]);
        let sent = seen.lock().unwrap()[1].1.clone();
        assert_eq!(sent, serde_json::to_value(&request).unwrap());
        assert_eq!(sent["claimFeeOutput"], true);
    }

    #[macros::async_test]
    async fn an_answer_for_another_asset_is_refused() {
        let wire = wire();
        let mut reply = wire["create"]["reverse"]["response"].clone();
        reply["assetId"] = json!("22".repeat(32));
        let (client, seen) = maker(wire["pairResponses"]["reverse"].clone(), reply);
        let request = reverse_request(|r| {
            r.as_object_mut().unwrap().remove("pairHash");
        });
        let error = client
            .create_reverse_swap(&request, BTC, LIQUID, &lusdt_pin())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Protocol(_)), "{error:?}");
        assert_eq!(methods(&seen), ["GET", "POST"]);
    }

    #[macros::async_test]
    async fn a_pinned_card_is_the_one_this_client_fetched() {
        let wire = wire();
        let (client, seen) = maker(
            wire["pairResponses"]["reverse"].clone(),
            wire["create"]["reverse"]["response"].clone(),
        );
        let pairs = client.get_reverse_pairs().await.unwrap();
        let hash = pairs.get("BTC", "L-USDT").unwrap().hash.clone();
        let request = reverse_request(|r| r["pairHash"] = json!(hash));
        client
            .create_reverse_swap(&request, BTC, LIQUID, &lusdt_pin())
            .await
            .unwrap();
        // The caller's fetch, the asset cross-check and the create.
        assert_eq!(methods(&seen), ["GET", "GET", "POST"]);
    }

    #[macros::async_test]
    async fn a_card_this_client_never_fetched_is_refused_before_any_request() {
        let wire = wire();
        let (client, seen) = maker(
            wire["pairResponses"]["reverse"].clone(),
            wire["create"]["reverse"]["response"].clone(),
        );
        let error = client
            .create_reverse_swap(&reverse_request(|_| ()), BTC, LIQUID, &lusdt_pin())
            .await
            .unwrap_err();
        assert!(error.message().contains("pairHash"), "{error:?}");
        assert!(methods(&seen).is_empty(), "{:?}", methods(&seen));
    }

    /// Every one of these is the caller's mistake, so nothing may be sent.
    #[macros::async_test]
    async fn an_unusable_request_never_reaches_the_maker() {
        let (client, seen) = maker(json!({}), json!({}));
        let drop_field = |field: &'static str| {
            move |r: &mut Value| {
                r.as_object_mut().unwrap().remove(field);
            }
        };
        let no_pins = CreatePins::default();

        let reverse = [
            (reverse_request(drop_field("invoiceAmount")), "exactly one"),
            (
                reverse_request(|r| r["onchainAmount"] = json!(90_000)),
                "exactly one",
            ),
            (
                reverse_request(|r| {
                    drop_field("invoiceAmount")(r);
                    drop_field("pairHash")(r);
                    r["onchainAmount"] = json!(90_000);
                }),
                "pair_hash",
            ),
            (reverse_request(drop_field("preimageHash")), "preimage_hash"),
            (reverse_request(|r| r["to"] = json!("DOGE")), "DOGE"),
        ];
        for (request, message) in reverse {
            let error = client
                .create_reverse_swap(&request, BTC, LIQUID, &lusdt_pin())
                .await
                .unwrap_err();
            assert!(matches!(error, Error::InvalidArgument(_)), "{error:?}");
            assert!(error.message().contains(message), "{error:?}");
        }

        let rgb = reverse_request(|r| r["to"] = json!("USDT-RGB"));
        let error = client
            .create_reverse_swap(&rgb, BTC, BTC, &no_pins)
            .await
            .unwrap_err();
        assert!(error.message().contains("rgb_contract_id"), "{error:?}");
        let error = client
            .create_reverse_swap(
                &reverse_request(drop_field("pairHash")),
                BTC,
                LIQUID,
                &no_pins,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("lusdt_asset_id"), "{error:?}");
        // The request's symbols have to belong to the chains they are for.
        let error = client
            .create_reverse_swap(&reverse_request(|_| ()), BTC, BTC, &lusdt_pin())
            .await
            .unwrap_err();
        assert!(error.message().contains("not valid for chain"), "{error:?}");

        let mut chain = wire()["create"]["chain"]["userAmountRequest"].clone();
        chain.as_object_mut().unwrap().remove("claimPublicKey");
        let error = client
            .create_chain_swap(
                &serde_json::from_value(chain).unwrap(),
                BTC,
                LIQUID,
                &lusdt_pin(),
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("claim_public_key"), "{error:?}");

        assert!(methods(&seen).is_empty(), "{:?}", methods(&seen));
    }
}
