//! Requests to the maker: credentials bound to its origin, redirects refused when

//! they would leak one, bodies bounded and never quoted in an error.

use super::*;

/// Whether two URLs share an origin — scheme, host and effective port.
///
/// The unit a credential is scoped to. A different port on the same host is a
/// different server, and `http` to a host is a different server from `https` to
/// it, so neither is folded away here.
pub(crate) fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether a *single* hop from `sent_to` to `came_from` made an HTTP client strip
/// [`API_KEY_HEADER`] on the way.
///
/// Deliberately *not* [`same_origin`]. `reqwest` compares host and effective
/// port and ignores the scheme entirely, so this mirrors that rule rather than
/// the stricter one the SDK uses to decide what counts as the maker. The gap
/// between the two is `https://h` → `http://h:443`, where the key is re-sent in
/// the clear.
///
/// "Single" is the load-bearing word, and the reason the caller of this cannot
/// promise the key stayed put. `reqwest` applies its rule to each hop against
/// the one before it (`remove_sensitive_headers(headers, next, previous)`),
/// while a [`reqwest::Response`] carries only the URL the chain *ended* at — no
/// hop list, no `redirected` flag, on either target. So `https://maker` →
/// `http://maker:443` → `https://elsewhere` ends somewhere this returns `true`
/// for, having leaked the key in the clear on the first hop.
pub(super) fn redirect_strips_api_key(sent_to: &reqwest::Url, came_from: &reqwest::Url) -> bool {
    sent_to.host_str() != came_from.host_str()
        || sent_to.port_or_known_default() != came_from.port_or_known_default()
}

/// What a caller should do about the partner key after a redirect off
/// the maker. See [`BoltzApiClientV2::reject_credential_leaking_redirect`].
///
/// Neither branch claims more than the SDK can see, which is the origin the
/// response came back from and nothing about how it got there — see
/// [`redirect_strips_api_key`]. So the reassuring branch is scoped to the hop it
/// can actually account for, and names the chain it cannot: an intermediate hop
/// that changed only the scheme would have kept the key, and a partner told
/// flatly that there was nothing to revoke would leave a leaked permanent
/// credential live.
pub(super) fn api_key_redirect_advice(sent_to: &reqwest::Url, came_from: &reqwest::Url) -> String {
    if redirect_strips_api_key(sent_to, came_from) {
        return format!(
            "; the response came back from a different host or port, so a direct hop \
             there dropped {API_KEY_HEADER} and the partner key did not \
             travel — but nothing this response says came from the maker. If the \
             maker answered with a chain of redirects rather than one, an earlier hop \
             could have changed only the scheme and kept the key: this SDK sees only \
             where the chain ended, so treat the key as exposed unless you can rule \
             that out"
        );
    }
    "; the redirect changed only the scheme, which native HTTP clients do not treat \
     as cross-origin — assume the partner key reached that host, in the \
     clear if the hop was to http, and revoke it"
        .to_string()
}

/// The `/v2` routes that create a swap, relative to the client's base URL —
/// the ones the maker attributes. The corridor's `POST /v1/swap` is the fifth;
/// it hangs off the origin rather than `/v2`, so
/// `BoltzApiClientV2::is_swap_creation` checks it separately.
const SWAP_CREATION_ENDPOINTS: [&str; 4] =
    ["swap/submarine", "swap/reverse", "swap/chain", "swap/pay"];

/// A maker's answer, read within the transport limit as it arrived: the
/// status, the URL the request ended at, the headers and the body text.
///
/// One shape on both targets. Native fills it from a [`reqwest::Response`];
/// the browser from the [`web_sys::Response`] of a `fetch` that
/// [`BoltzApiClientV2::send`] issued itself, so that the redirect policy and
/// body-size policy are the SDK's on both. Every caller reads the body, and
/// reading it here keeps the per-request deadline covering the whole exchange.
#[derive(Debug)]
pub(crate) struct MakerResponse {
    status: reqwest::StatusCode,
    url: reqwest::Url,
    headers: reqwest::header::HeaderMap,
    body: String,
}

/// Owns a fetch's `AbortController` and aborts it on drop, so an exchange that
/// is abandoned — by its deadline or by the caller dropping the future — does
/// not keep running in the browser.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(super) struct AbortOnDrop(pub(super) web_sys::AbortController);

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The browser's `fetch` request for a maker request reqwest has built:
/// method, URL, headers and body carried over, `redirect: "error"` set.
///
/// `redirect: "error"` is what keeps a credential on the maker's origin. The
/// browser rejects the fetch at the first `3xx` instead of following it, so
/// [`SWAP_AUTH_HEADER`] — a custom header, which `fetch` does *not* strip on a
/// cross-origin hop the way it strips `Authorization` — never leaves for the
/// host a `Location` names. No `credentials` mode is set: the maker API uses
/// no cookies, and the default (`same-origin`) attaches none cross-origin.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(super) fn browser_fetch_request(
    request: &reqwest::Request,
) -> Result<(web_sys::Request, AbortOnDrop), Error> {
    let url = request.url();
    let failure = |cause: wasm_bindgen::JsValue| fetch_failure(url, cause);
    let abort = AbortOnDrop(web_sys::AbortController::new().map_err(failure)?);
    let init = web_sys::RequestInit::new();
    init.set_method(request.method().as_str());
    init.set_redirect(web_sys::RequestRedirect::Error);
    init.set_signal(Some(&abort.0.signal()));
    let headers = web_sys::Headers::new().map_err(failure)?;
    for (name, value) in request.headers() {
        let value = value.to_str().map_err(|_| {
            Error::Protocol(format!(
                "header {name} is not text and cannot be sent by a browser"
            ))
        })?;
        headers.append(name.as_str(), value).map_err(failure)?;
    }
    init.set_headers(&headers);
    if let Some(body) = request.body() {
        let bytes = body.as_bytes().ok_or_else(|| {
            Error::Protocol(format!(
                "a streaming body cannot be sent to {url} from a browser"
            ))
        })?;
        init.set_body(&js_sys::Uint8Array::from(bytes));
    }
    let request = web_sys::Request::new_with_str_and_init(url.as_str(), &init).map_err(failure)?;
    Ok((request, abort))
}

/// A `fetch` that was rejected before any response arrived.
///
/// The browser reports a refused redirect, a CORS failure, a network error
/// and an aborted deadline all as one `TypeError`, so the message names each.
/// What it can promise is the negative: nothing was followed, so whatever the
/// request carried went to the maker's origin and nowhere else.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(super) fn fetch_failure(url: &reqwest::Url, cause: wasm_bindgen::JsValue) -> Error {
    use wasm_bindgen::JsCast;
    let cause = cause
        .dyn_ref::<js_sys::Error>()
        .map(|error| String::from(error.message()))
        .or_else(|| cause.as_string())
        .unwrap_or_else(|| "no detail".to_string());
    Error::Generic(format!(
        "the browser rejected the request to {url} ({cause}): a redirect the SDK refuses \
         to follow, a CORS failure, a network error or the deadline; nothing was sent \
         anywhere but that origin"
    ))
}

/// Whether `host` is a literal name for this machine.
///
/// This deliberately does not resolve DNS: a hostname that happens to resolve
/// to loopback now can resolve elsewhere later and is not eligible for HTTP.
fn is_loopback(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.trim_start_matches('[').trim_end_matches(']').parse() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
}

impl MakerResponse {
    pub fn status(&self) -> reqwest::StatusCode {
        self.status
    }

    /// The URL the response came from. With redirects refused it is the one
    /// the request was addressed to; a caller-supplied native client that
    /// follows them may end elsewhere, which
    /// [`BoltzApiClientV2::reject_credential_leaking_redirect`] reports.
    pub fn url(&self) -> &reqwest::Url {
        &self.url
    }

    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        &self.headers
    }

    pub fn into_text(self) -> String {
        self.body
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(super) async fn from_reqwest(response: reqwest::Response) -> Result<Self, Error> {
        let status = response.status();
        let url = response.url().clone();
        let headers = response.headers().clone();
        let body =
            response_body::reqwest_text(response, MAKER_RESPONSE_BODY_LIMIT, "maker").await?;
        Ok(Self {
            status,
            url,
            headers,
            body,
        })
    }

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    pub(super) async fn from_browser(
        response: web_sys::Response,
        sent_to: reqwest::Url,
    ) -> Result<Self, Error> {
        let failure = |cause: wasm_bindgen::JsValue| fetch_failure(&sent_to, cause);
        let status = reqwest::StatusCode::from_u16(response.status()).map_err(|_| {
            Error::Protocol(format!(
                "the maker at {sent_to} answered with HTTP status {}, which is not one",
                response.status()
            ))
        })?;
        // `Response.url` is the final URL of the fetch, or empty for a
        // synthetic response; an empty one is read as "where it was sent".
        let url = match response.url() {
            url if url.is_empty() => sent_to.clone(),
            url => reqwest::Url::parse(&url)?,
        };
        let mut headers = reqwest::header::HeaderMap::new();
        // The browser exposes only the headers CORS lets this origin read; the
        // rest are absent here as they are absent to any script on the page.
        for entry in js_sys::try_iter(&response.headers().entries())
            .map_err(failure)?
            .into_iter()
            .flatten()
        {
            let entry = entry.map_err(failure)?;
            let pair = js_sys::Array::from(&entry);
            let (Some(name), Some(value)) = (pair.get(0).as_string(), pair.get(1).as_string())
            else {
                continue;
            };
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.append(name, value);
            }
        }
        let body =
            response_body::browser_text(&response, MAKER_RESPONSE_BODY_LIMIT, "maker", failure)
                .await?;
        Ok(Self {
            status,
            url,
            headers,
            body,
        })
    }
}

impl BoltzApiClientV2 {
    /// Validate and normalize the base URL shared by every maker constructor.
    pub(super) fn validate_maker_url(base_url: String) -> Result<(String, reqwest::Url), Error> {
        let url = reqwest::Url::parse(&base_url)?;
        let Some(host) = url.host_str() else {
            return Err(Error::Protocol(
                "maker URL must name a host so requests stay bound to one origin".to_string(),
            ));
        };
        let has_userinfo = base_url
            .split_once("://")
            .and_then(|(_, remainder)| remainder.split('/').next())
            .is_some_and(|authority| authority.contains('@'));
        if has_userinfo || !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Protocol(format!(
                "maker URL for {host} must not contain a username or password"
            )));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(Error::Protocol(format!(
                "maker URL for {host} must not contain a query or fragment"
            )));
        }
        match url.scheme() {
            "https" => {}
            "http" if is_loopback(host) => {}
            "http" => {
                return Err(Error::Protocol(format!(
                    "refusing plain HTTP for remote maker {host}; use HTTPS, or a literal \
                     loopback host for local development"
                )))
            }
            scheme => {
                return Err(Error::Protocol(format!(
                    "maker URL for {host} uses {scheme}; only HTTP(S) is supported"
                )))
            }
        }

        let normalized = url.as_str().trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&normalized)?;
        Ok((normalized, parsed))
    }

    /// The client every constructor here builds: `reqwest::Client::new` except
    /// that it never follows a redirect.
    ///
    /// [`Self::accept_quote`] sends the per-swap credential in
    /// [`SWAP_AUTH_HEADER`], and reqwest strips only `Authorization`, `Cookie`
    /// and `Proxy-Authorization` when a redirect crosses origins — a custom
    /// header rides along to whatever host the `Location` names. Against a
    /// plain-HTTP maker ([`BOLTZ_REGTEST`], or a self-hosted one) a network
    /// attacker answering `302` would collect the taker's full capability over
    /// that swap; a compromised maker could hand it to a third party the same
    /// way. The maker API redirects nowhere, so declining to follow costs
    /// nothing: a stray `3xx` surfaces as its own status instead of being
    /// chased.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(super) fn default_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            // Same failure mode as `reqwest::Client::new`, which panics here
            // too: nothing in this builder can fail but TLS backend init.
            .expect("reqwest client with a redirect policy and no other configuration")
    }

    /// `reqwest` sets no `RequestInit.redirect` on wasm, so a client built here
    /// carries no redirect policy — and none is needed, because in the browser
    /// this module does not let reqwest send at all. [`Self::send`] builds the
    /// request through reqwest, so the headers and the deadline are assembled
    /// the same way on both targets, then issues the `fetch` itself with
    /// `redirect: "error"`, which is the one place the browser lets a caller
    /// decline to follow a redirect.
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    pub(super) fn default_http_client() -> reqwest::Client {
        reqwest::Client::new()
    }

    /// Keep the maker's [`ATTRIBUTION_HEADER`] answer, and warn when a create
    /// sent with a partner key came back unattributed.
    fn record_attribution(&self, response: &MakerResponse, creates: bool) {
        if !response.status().is_success() {
            return;
        }
        let Some(value) = response.headers().get(ATTRIBUTION_HEADER) else {
            return;
        };
        let answered = MakerAttribution::parse(value.to_str().unwrap_or("<not text>"));
        if creates {
            if let Some(api_key) = self.api_key() {
                if answered != MakerAttribution::ApiKey {
                    log::warn!(
                        "{} sent partner key {}, but the maker stored the swap with \
                         attribution `{answered}`: it did not recognise the key (unknown, \
                         revoked or for the other environment), so the swap is not \
                         attributed to that partner",
                        response.url().path(),
                        api_key.redacted(),
                    );
                }
            }
        }
        *self
            .last_attribution
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(answered);
    }

    /// Make a GET request. Returns the Response
    pub(super) async fn get_response(&self, end_point: &str) -> Result<MakerResponse, Error> {
        self.get_response_at(format!("{}/{}", self.base_url, end_point), None)
            .await
    }

    /// GET an absolute URL with every guard a `/v2` GET gets. Split out so
    /// the corridor, which lives beside `/v2` rather than under it, reaches
    /// the same origin through the same checks instead of a second client.
    pub(super) async fn get_response_at(
        &self,
        url: String,
        swap_auth: Option<&str>,
    ) -> Result<MakerResponse, Error> {
        let req_builder = self.http_client.get(&url);
        let req_builder = req_builder.timeout(self.timeout);
        let req_builder = Self::maybe_add_swap_auth(req_builder, swap_auth)?;
        let req_builder = self.maybe_add_api_key(req_builder, &url)?;
        let response = self.send(req_builder).await?;
        self.reject_credential_leaking_redirect(&response, self.credentials_sent(swap_auth))?;
        self.record_attribution(&response, false);
        Ok(response)
    }

    /// Make a GET request. Returns the Response as text
    pub(super) async fn get(&self, end_point: &str) -> Result<String, Error> {
        Ok(self.get_response(end_point).await?.into_text())
    }

    pub(super) fn parse_value(body: String) -> Value {
        serde_json::from_str::<Value>(&body).unwrap_or(Value::String(body))
    }

    /// Same as [`Self::post_json`], with the per-swap taker credential in
    /// [`SWAP_AUTH_HEADER`] when the caller holds one.
    pub(super) async fn post_json_with_swap_auth<T: DeserializeOwned>(
        &self,
        end_point: &str,
        data: impl Serialize,
        swap_auth: Option<&str>,
    ) -> Result<T, Error> {
        // `post_response` already checked the redirect: every credential this
        // client can send goes on in `request_response`, so that is the one place
        // that knows what a response might have carried away.
        let response = self.post_response(end_point, data, swap_auth).await?;
        Self::parse_json_response(response)
    }

    /// The credential headers a request just went out with: the per-swap
    /// `swapAuth` when the caller passed one, and the partner key when
    /// this client carries one.
    fn credentials_sent(&self, swap_auth: Option<&str>) -> Vec<&'static str> {
        let mut sent = Vec::new();
        if swap_auth.is_some() {
            sent.push(SWAP_AUTH_HEADER);
        }
        if self.api_key().is_some() {
            sent.push(API_KEY_HEADER);
        }
        sent
    }

    /// Fail a credential-bearing request that came back from a host other than
    /// the one it was addressed to.
    ///
    /// [`Self::default_http_client`] follows no redirects, and in the browser
    /// [`Self::send`] issues every fetch with `redirect: "error"`, so this
    /// cannot fire for a client built here on either target. It can for a
    /// caller-supplied native client ([`Self::with_client`]) built on reqwest's
    /// default policy, which follows. An *authenticated* client is narrower
    /// still: both [`KaleidoMakerClient`] constructors set `Policy::none()`
    /// themselves, so for one of those this is unreachable.
    ///
    /// The hop has already happened by the time this runs, so this prevents
    /// nothing. What it does is refuse to hand back a response the maker did not
    /// send, and — where a credential went with it — make the disclosure
    /// visible, which is the difference between a credential the caller knows to
    /// treat as burnt and one they do not.
    ///
    /// It is a backstop and not the guarantee, because a [`reqwest::Response`]
    /// reports only the URL the chain *ended* at — no hop list, no `redirected`
    /// flag. A chain that detoured through another host and came back to the
    /// maker is therefore indistinguishable from no redirect at all, and
    /// [`SWAP_AUTH_HEADER`] would have ridden along to the detour. Only owning
    /// the redirect policy closes that, which is what
    /// [`Self::default_http_client`], [`Self::send`] in the browser and both
    /// [`KaleidoMakerClient`] constructors do.
    ///
    /// [`KaleidoMakerClient`]: crate::partner::KaleidoMakerClient
    ///
    /// The two credentials do not travel alike, and the message says which
    /// happened, because the reactions differ. [`SWAP_AUTH_HEADER`] is a custom
    /// header and rides along unconditionally, so it is always disclosed and the
    /// swap is always burnt.
    ///
    /// [`API_KEY_HEADER`] is stripped by the redirect — but on a *narrower* rule
    /// than the one this function calls an origin. `reqwest` drops it when the
    /// host or the port changes and does not look at the scheme at all
    /// (`redirect::remove_sensitive_headers`), so an `https` maker redirected to
    /// `http://same-host:443/…` re-sends the key **in cleartext**. That is the
    /// case [`same_origin`] catches and reqwest does not, and telling the partner
    /// there was nothing to revoke would be exactly wrong there. So the reaction
    /// is chosen from reqwest's rule, not from ours. Browsers are stricter — a
    /// scheme change is cross-origin to `fetch`, which drops `Authorization`
    /// with the rest of the CORS non-wildcard headers — so the advice is
    /// pessimistic there rather than wrong.
    fn reject_credential_leaking_redirect(
        &self,
        response: &MakerResponse,
        carried: Vec<&'static str>,
    ) -> Result<(), Error> {
        if carried.is_empty() {
            return Ok(());
        }
        let sent_to = &self.parsed_base_url;
        let came_from = response.url();
        if same_origin(sent_to, came_from) {
            return Ok(());
        }

        // Named the way the destination differs, port included: a hop between
        // two ports on one host would otherwise read as a redirect to the host
        // it was already talking to, which reads like a bug in the SDK.
        let mut message = format!(
            "a request carrying {} was redirected to {}, which is not the maker it \
             was addressed to ({})",
            carried.join(" and "),
            came_from.origin().ascii_serialization(),
            sent_to.origin().ascii_serialization(),
        );
        if carried.contains(&SWAP_AUTH_HEADER) {
            message.push_str(&format!(
                "; {SWAP_AUTH_HEADER} is a custom header and follows a redirect, so \
                 the per-swap credential reached that host — treat it as disclosed \
                 and do not reuse the swap"
            ));
        }
        if carried.contains(&API_KEY_HEADER) {
            message.push_str(&api_key_redirect_advice(sent_to, came_from));
        }
        Err(Error::Protocol(message))
    }

    /// Decide what a response body means, given the status it arrived with.
    ///
    /// The two failures are not the same failure. A non-success status is the
    /// maker rejecting the request, and its body — `invalid_swap_auth`,
    /// `pair_hash_mismatch` — is what makes the rejection diagnosable, so it is
    /// kept verbatim. A success status whose body does not deserialize means the
    /// request worked and the two sides disagree on the schema; that reports as
    /// [`Error::HTTPResponseBodyInvalid`], describing the mismatch without
    /// reproducing the body.
    pub(super) fn json_from_body<T: DeserializeOwned>(
        status: reqwest::StatusCode,
        body: String,
    ) -> Result<T, Error> {
        if !status.is_success() {
            return Err(Error::HTTPStatusNotSuccess(status, Self::parse_value(body)));
        }

        match serde_json::from_str::<T>(&body) {
            Ok(parsed) => Ok(parsed),
            Err(e) => Err(Error::HTTPResponseBodyInvalid(
                status,
                Self::describe_parse_error(&body, &e),
            )),
        }
    }

    /// Describe a body that did not deserialize, without reproducing it.
    ///
    /// The body of a create response is not safe to log. The maker returns
    /// `swapAuth` — the per-swap taker credential — on every create, and sends
    /// it whether or not the SDK models the field, so a schema disagreement
    /// anywhere in the response would otherwise put the credential wherever this
    /// error goes: `Error::message()` formats it, the WebAssembly binding turns
    /// it into a JS `Error` message, and callers log those.
    ///
    /// What is kept is serde_json's own message, because it is the diagnosis —
    /// the missing field, the type that did not fit, a line/column into the
    /// body. What that message may also contain is a value serde read out of the
    /// body, and serde puts every such value in a delimited run:
    ///
    /// - A double-quoted run is a string serde echoed with `{:?}`, from an
    ///   `invalid type` or `invalid value`. Always a body value, so always
    ///   replaced.
    /// - A backticked run is either a name out of the schema — `missing field`,
    ///   `expected one of` — or the value of an unknown enum variant, which
    ///   serde renders identically. The body is what tells them apart, so a
    ///   backticked run is replaced exactly when the body carries that string as
    ///   a scalar. `SwapRestoreResponse::swap_type` makes this reachable, and a
    ///   maker credential landing in an enum-typed field would otherwise have
    ///   survived verbatim.
    ///
    /// Prose outside a delimited run is never touched, so nothing can mangle the
    /// diagnosis. Then come the body's top-level keys, which serde does not
    /// report for a type mismatch: names are the schema under dispute, and the
    /// values are the secret.
    fn describe_parse_error(body: &str, e: &serde_json::Error) -> String {
        // One parse, shared by both halves. `None` when the body is not JSON at
        // all, in which case serde's error is a syntax error and carries no
        // body content to redact.
        let body = serde_json::from_str::<Value>(body).ok();

        let mut scalars = HashSet::new();
        if let Some(body) = &body {
            Self::collect_scalars(body, &mut scalars);
        }
        let mut described = Self::redact_body_values(&e.to_string(), &scalars);

        if let Some(keys) = body.as_ref().and_then(Self::top_level_keys) {
            described.push_str("; body keys: ");
            described.push_str(&keys);
        }

        described
    }

    /// Every scalar the body carries, rendered the way serde renders it in a
    /// message. Object keys are deliberately excluded: a key is a name from the
    /// schema under dispute, which [`Self::describe_parse_error`] reports on
    /// purpose. `serde_json` caps its own recursion when building a [`Value`],
    /// so the depth here is bounded by the parse that produced it.
    pub(super) fn collect_scalars(body: &Value, into: &mut HashSet<String>) {
        match body {
            Value::Object(fields) => fields.values().for_each(|v| Self::collect_scalars(v, into)),
            Value::Array(items) => items.iter().for_each(|v| Self::collect_scalars(v, into)),
            Value::String(s) => {
                into.insert(s.clone());
            }
            Value::Number(n) => {
                into.insert(n.to_string());
            }
            Value::Bool(b) => {
                into.insert(b.to_string());
            }
            Value::Null => {}
        }
    }

    /// Replace the body's own values where serde quoted them back, leaving the
    /// rest of its message alone. See [`Self::describe_parse_error`] for which
    /// runs are body values and why.
    pub(super) fn redact_body_values(message: &str, scalars: &HashSet<String>) -> String {
        let mut out = String::with_capacity(message.len());
        let mut run = String::new();
        let mut delimiter = None;
        let mut escaped = false;

        for c in message.chars() {
            let Some(opened) = delimiter else {
                out.push(c);
                if c == '"' || c == '`' {
                    delimiter = Some(c);
                    run.clear();
                }
                continue;
            };

            // Only `{:?}` escapes, and only inside the run it wrote, so a `\"`
            // there is part of the value rather than its end.
            if opened == '"' && escaped {
                escaped = false;
                run.push(c);
            } else if opened == '"' && c == '\\' {
                escaped = true;
            } else if c == opened {
                if opened == '"' || scalars.contains(&run) {
                    out.push_str(Self::REDACTED);
                } else {
                    out.push_str(&run);
                }
                out.push(c);
                delimiter = None;
            } else {
                run.push(c);
            }
        }

        // A run serde never closed is a value of unknown extent. Drop it.
        if delimiter.is_some() {
            out.push_str(Self::REDACTED);
        }

        out
    }

    /// The body's top-level object keys, sorted and bounded by
    /// [`Self::PARSE_ERROR_KEY_BUDGET`]. `None` when there are none to report:
    /// an empty object, an array, or a scalar.
    fn top_level_keys(body: &Value) -> Option<String> {
        let mut keys: Vec<&str> = body.as_object()?.keys().map(String::as_str).collect();
        // Deterministic regardless of how `serde_json::Map` is ordered.
        keys.sort_unstable();

        let mut listed = String::new();
        let mut omitted = 0usize;
        for key in keys {
            if listed.len() + key.len() > Self::PARSE_ERROR_KEY_BUDGET {
                omitted += 1;
                continue;
            }
            if !listed.is_empty() {
                listed.push_str(", ");
            }
            listed.push_str(key);
        }

        if listed.is_empty() {
            return None;
        }
        if omitted > 0 {
            listed.push_str(&format!(" (+{omitted} more)"));
        }

        Some(listed)
    }

    /// Make a POST request. Returns the Response
    pub(super) async fn post_response(
        &self,
        end_point: &str,
        data: impl Serialize,
        swap_auth: Option<&str>,
    ) -> Result<MakerResponse, Error> {
        let url = format!("{}/{}", self.base_url, end_point);
        self.request_response(Method::POST, url, data, swap_auth)
            .await
    }

    pub(super) async fn request(
        &self,
        method: Method,
        url: String,
        data: impl Serialize,
    ) -> Result<Value, Error> {
        let response = self
            .request_response(method.clone(), url, data, None)
            .await?;
        Self::parse_json_response(response)
    }

    pub(super) async fn request_response(
        &self,
        method: Method,
        url: String,
        data: impl Serialize,
        swap_auth: Option<&str>,
    ) -> Result<MakerResponse, Error> {
        let method_str = method.to_string();
        let creates = self.is_swap_creation(&method, &url);
        let req_builder = self.http_client.request(method, &url).json(&data);
        let req_builder = req_builder.timeout(self.timeout);
        let req_builder = Self::maybe_add_swap_auth(req_builder, swap_auth)?;
        let req_builder = self.maybe_add_api_key(req_builder, &url)?;
        match self.send(req_builder).await {
            Ok(response) => {
                self.reject_credential_leaking_redirect(
                    &response,
                    self.credentials_sent(swap_auth),
                )?;
                self.record_attribution(&response, creates);
                Ok(response)
            }
            Err(e) => {
                log::error!("{method_str} error: {e:#?}");
                Err(e)
            }
        }
    }

    /// Attach the partner key — and only to the exact origin
    /// it was configured for.
    ///
    /// The key names an organization to the KaleidoSwap maker and to nobody
    /// else. Esplora, the Platform API, a merchant webhook and a second maker
    /// are all hosts that would learn a permanent credential they have no use
    /// for, and any one of them could then attribute its own swaps to that
    /// organization. Every URL this client builds is `base_url` plus a path, so
    /// the comparison holds structurally; it is written out anyway, because
    /// "the code currently only builds URLs one way" is not a property the type
    /// system is checking, and a mismatch here means the key was about to go
    /// somewhere it was never meant to.
    pub(super) fn maybe_add_api_key(
        &self,
        req_builder: RequestBuilder,
        url: &str,
    ) -> Result<RequestBuilder, Error> {
        let Some(api_key) = self.api_key() else {
            return Ok(req_builder);
        };
        let target = reqwest::Url::parse(url)?;
        if !same_origin(&self.parsed_base_url, &target) {
            return Err(Error::Protocol(format!(
                "refusing to send partner key {} to {} — it is bound to {}",
                api_key.redacted(),
                target.host_str().unwrap_or(url),
                self.parsed_base_url.host_str().unwrap_or(&self.base_url),
            )));
        }
        Ok(req_builder.header(API_KEY_HEADER, api_key.bearer_header_value()?))
    }

    /// Whether `method url` is one of the exact swap-creation requests this
    /// client builds.
    fn is_swap_creation(&self, method: &Method, url: &str) -> bool {
        *method == Method::POST
            && (SWAP_CREATION_ENDPOINTS
                .iter()
                .any(|end_point| url == format!("{}/{end_point}", self.base_url))
                || self
                    .corridor_root()
                    .is_ok_and(|root| url == format!("{root}/v1/swap")))
    }

    /// Attach the per-swap taker credential, rejecting a value that cannot be
    /// a header before it reaches the wire.
    ///
    /// `reqwest` would otherwise swallow the malformed value and surface it as
    /// a generic send failure at the end of the request, which reads like the
    /// maker refused the swap rather than like a bad credential — the one
    /// distinction a caller debugging a stored `swapAuth` needs. An empty
    /// string is rejected too: it is a well-formed header the maker can only
    /// answer `401`, so failing here says what actually went wrong.
    pub(super) fn maybe_add_swap_auth(
        req_builder: RequestBuilder,
        swap_auth: Option<&str>,
    ) -> Result<RequestBuilder, Error> {
        let Some(swap_auth) = swap_auth else {
            return Ok(req_builder);
        };
        if swap_auth.is_empty() {
            return Err(Error::Protocol(format!(
                "swap auth credential is empty — pass no credential at all for a \
                 maker that issues none, rather than an empty {SWAP_AUTH_HEADER}"
            )));
        }
        let mut value = HeaderValue::from_str(swap_auth).map_err(|_| {
            Error::Protocol(format!(
                "swap auth credential is not a valid {SWAP_AUTH_HEADER} value"
            ))
        })?;
        // Keeps the credential out of hyper's header dumps and, over HTTP/2,
        // out of the HPACK dynamic table that a connection-level observer or a
        // later request on the same connection could otherwise index it into.
        value.set_sensitive(true);
        Ok(req_builder.header(SWAP_AUTH_HEADER, value))
    }
}
