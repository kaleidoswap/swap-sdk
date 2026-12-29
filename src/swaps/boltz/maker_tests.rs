//! Tests of what this SDK adds to the Boltz API client.

use super::*;
use bitcoin::hashes::Hash as _;

#[macros::test_all]
fn websocket_url_changes_only_the_parsed_scheme() {
    let cases = [
        ("http://localhost:9001/v2", "ws://localhost:9001/v2/ws"),
        (
            "https://http-maker.example:8443/v2/http/",
            "wss://http-maker.example:8443/v2/http/ws",
        ),
    ];

    for (base_url, expected) in cases {
        assert_eq!(
            BoltzApiClientV2::new(base_url.to_string(), None)
                .unwrap()
                .get_ws_url(),
            expected,
        );
    }
}

/// A mature or nearly mature timeout must be refused before anything is
/// paid: the maker refunds at that height, and a claim then only leaks
/// the preimage.
#[macros::test_all]
fn timeout_headroom_refuses_mature_and_tight_timeouts() {
    assert!(ensure_timeout_headroom("x", 0, 10, 0).is_err());
    // Already mature.
    assert!(ensure_timeout_headroom("x", 100, 100, 0).is_err());
    assert!(ensure_timeout_headroom("x", 100, 150, 0).is_err());
    // Exactly at the margin is still too tight; one block past it is fine.
    assert!(ensure_timeout_headroom("x", 112, 100, 12).is_err());
    assert!(ensure_timeout_headroom("x", 113, 100, 12).is_ok());
    assert!(ensure_timeout_headroom("x", 101, 100, 0).is_ok());
    // Saturating: an absurd margin cannot wrap into acceptance.
    assert!(ensure_timeout_headroom("x", u32::MAX, 10, u32::MAX).is_err());
}

/// Chain swaps: the claim leg needs headroom, our own lock must not be
/// refundable yet, and it must outlast the server's lock in wall-clock
/// terms even when the two legs sit on chains with different intervals.
#[macros::test_all]
fn chain_swap_timing_requires_our_lock_to_outlast_the_claim_leg() {
    let btc = Chain::Bitcoin(BitcoinChain::BitcoinRegtest);
    let lbtc = Chain::Liquid(crate::network::LiquidChain::LiquidRegtest);
    // BTC -> L-BTC: our lock 288 BTC blocks out (~48h), claim leg 1440
    // Liquid blocks out (~24h).
    assert!(ensure_chain_swap_timing(100 + 288, btc, 100, 5000 + 1440, lbtc, 5000, 60).is_ok());
    // Claim leg too close.
    assert!(ensure_chain_swap_timing(100 + 288, btc, 100, 5000 + 60, lbtc, 5000, 60).is_err());
    // Claim leg mature.
    assert!(ensure_chain_swap_timing(100 + 288, btc, 100, 4999, lbtc, 5000, 60).is_err());
    // Our lock already refundable.
    assert!(ensure_chain_swap_timing(100, btc, 100, 5000 + 1440, lbtc, 5000, 60).is_err());
    // Our BTC lock (~5h) does not outlast the Liquid claim leg (~24h).
    assert!(ensure_chain_swap_timing(100 + 30, btc, 100, 5000 + 1440, lbtc, 5000, 60).is_err());
    // L-BTC -> BTC: our Liquid lock 2880 blocks (~48h), claim leg 144 BTC blocks (~24h).
    assert!(ensure_chain_swap_timing(5000 + 2880, lbtc, 5000, 100 + 144, btc, 100, 6).is_ok());
    assert!(ensure_chain_swap_timing(5000 + 1440, lbtc, 5000, 100 + 144, btc, 100, 6).is_err());
    // On mainnet our lockup may not wait more than fourteen days.
    let main = Chain::Bitcoin(BitcoinChain::Bitcoin);
    let lmain = Chain::Liquid(LiquidChain::Liquid);
    assert!(ensure_chain_swap_timing(100 + 2016, main, 100, 5000 + 1440, lmain, 5000, 60).is_ok());
    assert!(ensure_chain_swap_timing(100 + 2017, main, 100, 5000 + 1440, lmain, 5000, 60).is_err());
}

/// A currency the SDK has no named accessor for must still survive
/// deserialization and stay reachable.
///
/// The pair maps used to be one struct field per currency, so serde
/// dropped every unknown key without a word — an `ARKD` submarine route
/// the server published simply never reached the caller, and the map came
/// back one entry shorter with nothing to indicate why. Both directions
/// are asserted: `to`-side currencies were always fine (they live inside
/// the inner map), and pinning that here keeps a future refactor from
/// re-introducing a struct on either level.
#[test]
fn pair_maps_keep_currencies_without_a_named_accessor() {
    let sub_pair = |hash: &str, rate: f64| {
        serde_json::json!({
            "hash": hash,
            "rate": rate,
            "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
            "fees": { "percentage": 0.5, "minerFees": 1_000 },
        })
    };
    let raw = serde_json::json!({
        "ARKD":   { "BTC": sub_pair("h1", 1.0) },
        "L-USDT": { "BTC": sub_pair("h2", 0.000012) },
    });
    let parsed: GetSubmarinePairsResponse = serde_json::from_value(raw).unwrap();

    assert!(
        parsed.get("ARKD", "BTC").is_some(),
        "ARKD -> BTC was dropped: {:?}",
        parsed.pairs.keys().collect::<Vec<_>>()
    );
    // The named accessor for a known currency still resolves.
    assert!(parsed.get_lusdt_to_btc_pair().is_some());
    // Serializing puts every currency back at the top level, so a response
    // that is parsed and re-emitted keeps its routes. (Field-level shape is
    // covered elsewhere; this asserts the currency keys specifically.)
    let round_tripped = serde_json::to_value(&parsed).unwrap();
    let mut keys: Vec<_> = round_tripped.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, vec!["ARKD".to_string(), "L-USDT".to_string()]);

    // Chain: the source side is where the drop happened (`L-USDT` and
    // `ARKD` both lacked a field), so assert a non-BTC source survives.
    let chain: GetChainPairsResponse = serde_json::from_value(serde_json::json!({
        "L-USDT": { "L-BTC": {
            "hash": "h3",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
            "fees": {
                "percentage": 0.5,
                "minerFees": { "server": 1_000, "user": { "lockup": 500, "claim": 500 } },
            },
        } },
    }))
    .unwrap();
    assert!(chain.get("L-USDT", "L-BTC").is_some());

    // Reverse: unknown `to` currencies were never dropped — keep it that way.
    let reverse: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
        "BTC": { "ARKD": {
            "hash": "h4",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 500, "claim": 500 } },
        } },
    }))
    .unwrap();
    assert!(reverse.get("BTC", "ARKD").is_some());
}

/// Every endpoint `default()` hands out must be a KaleidoSwap maker, and it
/// must be on the same chain as that network's default chain access — see
/// `signet_resolves_to_signet_not_testnet3`. Networks we run no maker on
/// error out; a third-party fallback would hand the caller a counterparty
/// they never chose.
/// A swap status must carry the history and failure detail the maker
/// sends, not just `status`.
///
/// The unmodelled fields were dropped by serde, so callers saw
/// `{"status": ...}` alone — no `events` to tell what a swap had done, and
/// no `failureReason` to say why it stopped.
#[test]
fn swap_status_keeps_the_maker_history_and_failure_fields() {
    // Exactly what the maker serves for a created reverse swap.
    let body = serde_json::json!({
        "events": [{"kind": "invoice_issued", "ts": 1_786_704_659_i64}],
        "failureDetails": null,
        "failureReason": null,
        "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
        "paymentStatus": "pending",
        "status": "swap.created",
        "type": "reverse",
    });

    let parsed: GetSwapResponse = serde_json::from_value(body).unwrap();
    assert_eq!(parsed.status, "swap.created");
    assert_eq!(parsed.id.as_deref(), Some("01KZZYB138E7C3HZX7Q1YBGAQG"));
    assert_eq!(parsed.swap_type.as_deref(), Some("reverse"));
    assert_eq!(parsed.payment_status.as_deref(), Some("pending"));
    assert_eq!(
        parsed.events.as_deref(),
        Some(
            [SwapEvent {
                kind: "invoice_issued".to_owned(),
                ts: 1_786_704_659,
                data: None,
            }]
            .as_slice()
        ),
    );

    // Round-trips back out under the wire names the maker uses.
    let out = serde_json::to_value(&parsed).unwrap();
    assert_eq!(out["type"], "reverse");
    assert_eq!(out["paymentStatus"], "pending");
    assert_eq!(out["events"][0]["kind"], "invoice_issued");

    // A Boltz maker sends none of them; that must still parse, and must
    // not invent keys on the way back out.
    let boltz: GetSwapResponse =
        serde_json::from_value(serde_json::json!({ "status": "invoice.set" })).unwrap();
    assert_eq!(boltz.status, "invoice.set");
    assert!(boltz.events.is_none());
    let out = serde_json::to_value(&boltz).unwrap();
    assert!(out.get("events").is_none());
    assert!(out.get("type").is_none());
}

/// `failureDetails` must never fail a whole swap status. Boltz sends an
/// object for an amount mismatch, the KaleidoSwap maker a string or
/// `null`; each is kept as text, so `status` stays readable.
#[test]
fn swap_status_keeps_failure_details_sent_as_text_or_object() {
    let parse = |details: Value| -> GetSwapResponse {
        serde_json::from_value(json!({
            "status": "transaction.lockupFailed",
            "failureReason": "invalid amount",
            "failureDetails": details,
        }))
        .unwrap()
    };

    let object = parse(json!({"actual": 50_200, "expected": 50_201}));
    assert_eq!(object.status, "transaction.lockupFailed");
    let text = object.failure_details.as_deref().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(text).unwrap(),
        json!({"actual": 50_200, "expected": 50_201}),
    );

    assert_eq!(
        parse(json!("payment timed out")).failure_details.as_deref(),
        Some("payment timed out"),
    );
    assert_eq!(parse(Value::Null).failure_details, None);
    assert_eq!(
        parse(json!(["a", 1])).failure_details.as_deref(),
        Some(r#"["a",1]"#)
    );

    // Absent entirely, as from a server that never sends it.
    let absent: GetSwapResponse =
        serde_json::from_value(json!({"status": "transaction.lockupFailed"})).unwrap();
    assert_eq!(absent.failure_details, None);
    assert!(serde_json::to_value(&absent)
        .unwrap()
        .get("failureDetails")
        .is_none());
}

/// The same, through `get_swap` and the response checks every maker
/// request goes through.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn get_swap_reads_a_status_with_object_failure_details() {
    let body = json!({
        "status": "transaction.lockupFailed",
        "failureReason": "invalid amount",
        "failureDetails": {"actual": 50_200, "expected": 50_201},
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
    .into_bytes();
    let (url, maker) = capture_one_request_answering(response);

    let swap = BoltzApiClientV2::new(url, None)
        .unwrap()
        .get_swap("01KZZYB138E7C3HZX7Q1YBGAQG")
        .await
        .unwrap();

    assert!(maker
        .join()
        .unwrap()
        .starts_with("GET /v2/swap/01KZZYB138E7C3HZX7Q1YBGAQG "));
    assert_eq!(swap.status, "transaction.lockupFailed");
    assert!(swap.failure_details.unwrap().contains("50201"));
}

/// All three create requests must put the caller's rate lock on the wire.
///
/// `pair_hash` was absent from `CreateReverseRequest` while submarine and
/// chain both carried it, so the maker had nothing to check a reverse swap
/// against and created it at whatever the rate happened to be — silently,
/// on exactly one of the three routes.
#[test]
fn every_create_request_serialises_pair_hash() {
    let hash = "20461469e74be40d9faa21ff9d1f654ab30387fbacb9a6e1c9473fab4d7e5f3c";
    let key: PublicKey = "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2"
        .parse()
        .unwrap();

    let reverse = serde_json::to_value(CreateReverseRequest {
        from: "BTC".to_owned(),
        to: "L-BTC".to_owned(),
        claim_public_key: key,
        invoice: None,
        invoice_amount: Some(100_000),
        onchain_amount: None,
        preimage_hash: None,
        pair_hash: Some(hash.to_owned()),
        description: None,
        description_hash: None,
        address: None,
        address_signature: None,
        referral_id: None,
        webhook: None,
        claim_fee_output: None,
    })
    .unwrap();
    assert_eq!(
        reverse["pairHash"], hash,
        "reverse must send the rate lock: {reverse}"
    );

    let submarine = serde_json::to_value(CreateSubmarineRequest {
        from: "L-USDT".to_owned(),
        to: "BTC".to_owned(),
        invoice: "lnbcrt1".to_owned(),
        refund_public_key: key,
        pair_hash: Some(hash.to_owned()),
        referral_id: None,
        webhook: None,
    })
    .unwrap();
    assert_eq!(submarine["pairHash"], hash);

    // Omitted stays omitted — the field is optional, not defaulted.
    let without = serde_json::to_value(CreateReverseRequest {
        from: "BTC".to_owned(),
        to: "L-BTC".to_owned(),
        claim_public_key: key,
        invoice: None,
        invoice_amount: Some(100_000),
        onchain_amount: None,
        preimage_hash: None,
        pair_hash: None,
        description: None,
        description_hash: None,
        address: None,
        address_signature: None,
        referral_id: None,
        webhook: None,
        claim_fee_output: None,
    })
    .unwrap();
    assert!(without.get("pairHash").is_none());
}

/// A chain create response as the KaleidoSwap maker sends it, with or
/// without the credential.
fn chain_create_response_json(swap_auth: Option<&str>) -> serde_json::Value {
    let mut value = serde_json::json!({
        "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
        "claimDetails": {
            "swapTree": {
                "claimLeaf": {"output": "00", "version": 196},
                "refundLeaf": {"output": "01", "version": 196},
            },
            "lockupAddress": "bcrt1qclaim",
            "serverPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "timeoutBlockHeight": 200,
            "amount": 100_000,
        },
        "lockupDetails": {
            "swapTree": {
                "claimLeaf": {"output": "02", "version": 196},
                "refundLeaf": {"output": "03", "version": 196},
            },
            "lockupAddress": "bcrt1qlockup",
            "serverPublicKey":
                "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
            "timeoutBlockHeight": 300,
            "amount": 100_000,
        },
    });
    if let Some(swap_auth) = swap_auth {
        value["swapAuth"] = serde_json::json!(swap_auth);
    }
    value
}

/// A BOLT11 invoice on `network` for `amount_msat`, signed with a fixed
/// test key, committing to `payment_hash`.
fn signed_invoice(
    network: lightning_invoice::Currency,
    amount_msat: Option<u64>,
    payment_hash: sha256::Hash,
) -> String {
    use lightning_invoice::{InvoiceBuilder, PaymentSecret};
    let secp = secp256k1::Secp256k1::new();
    let key = secp256k1::SecretKey::from_slice(&[41u8; 32]).unwrap();
    let builder = InvoiceBuilder::new(network)
        .description("reverse swap".to_string())
        .payment_hash(payment_hash)
        .payment_secret(PaymentSecret([7u8; 32]))
        .duration_since_epoch(std::time::Duration::from_secs(1_726_000_000))
        .min_final_cltv_expiry_delta(144);
    let builder = match amount_msat {
        Some(amount_msat) => builder.amount_milli_satoshis(amount_msat),
        None => builder,
    };
    builder
        .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
        .unwrap()
        .to_string()
}

fn reverse_create_response(invoice: Option<String>, onchain_amount: u64) -> CreateReverseResponse {
    serde_json::from_value(serde_json::json!({
        "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
        "invoice": invoice,
        "swapTree": {
            "claimLeaf": {"output": "00", "version": 196},
            "refundLeaf": {"output": "01", "version": 196},
        },
        "lockupAddress": "bcrt1qlockup",
        "refundPublicKey":
            "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
        "timeoutBlockHeight": 200,
        "onchainAmount": onchain_amount,
    }))
    .unwrap()
}

#[macros::test_all]
fn claim_fee_output_is_sent_only_when_asked_and_checked_against_the_fee_asset() {
    let mut request = reverse_create_request(Some(10_000));
    assert!(serde_json::to_value(&request)
        .unwrap()
        .get("claimFeeOutput")
        .is_none());
    request.claim_fee_output = Some(true);
    assert_eq!(
        serde_json::to_value(&request).unwrap()["claimFeeOutput"],
        serde_json::json!(true)
    );

    let output: ClaimFeeOutput =
        serde_json::from_value(serde_json::json!({ "assetId": "aa", "amount": 250 })).unwrap();
    assert_eq!(output.validated_amount(Some("aa")).unwrap(), 250);
    assert!(output.validated_amount(Some("bb")).is_err());
    assert!(output.validated_amount(None).is_err());
    let zero = ClaimFeeOutput {
        amount: 0,
        ..output
    };
    assert!(zero.validated_amount(Some("aa")).is_err());
}

fn reverse_create_request(invoice_amount: Option<u64>) -> CreateReverseRequest {
    CreateReverseRequest {
        from: "BTC".to_string(),
        to: "BTC".to_string(),
        claim_public_key: PublicKey::from_str(
            "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
        )
        .unwrap(),
        invoice: None,
        invoice_amount,
        onchain_amount: None,
        preimage_hash: None,
        description: None,
        description_hash: None,
        address: None,
        address_signature: None,
        referral_id: None,
        webhook: None,
        pair_hash: None,
        claim_fee_output: None,
    }
}

fn chain_create_request(
    user_lock_amount: Option<u64>,
    server_lock_amount: Option<u64>,
) -> CreateChainRequest {
    CreateChainRequest {
        from: "BTC".to_string(),
        to: "L-BTC".to_string(),
        preimage_hash: sha256::Hash::hash(&[1u8; 32]),
        claim_public_key: None,
        refund_public_key: None,
        user_lock_amount,
        server_lock_amount,
        pair_hash: None,
        referral_id: None,
        webhook: None,
        claim_fee_output: None,
    }
}

fn chain_create_response(lockup_amount: u64, claim_amount: u64) -> CreateChainResponse {
    let mut value = chain_create_response_json(None);
    value["lockupDetails"]["amount"] = serde_json::json!(lockup_amount);
    value["claimDetails"]["amount"] = serde_json::json!(claim_amount);
    serde_json::from_value(value).unwrap()
}

/// The maker generates the invoice, so its amount has to be the one the
/// caller asked for: an automated payer pays whatever the invoice says.
#[test]
fn reverse_invoice_amount_must_match_the_request() {
    use lightning_invoice::Currency as LnCurrency;
    let hash = sha256::Hash::hash(&[9u8; 32]);
    let invoice_for = |sat: Option<u64>| {
        Some(signed_invoice(
            LnCurrency::Regtest,
            sat.map(|sat| sat * 1_000),
            hash,
        ))
    };

    reverse_create_response(invoice_for(Some(100_000)), 99_000)
        .validate_amounts(&reverse_create_request(Some(100_000)), None)
        .unwrap();

    // A tenfold invoice with the right payment hash.
    let err = reverse_create_response(invoice_for(Some(1_000_000)), 99_000)
        .validate_amounts(&reverse_create_request(Some(100_000)), None)
        .unwrap_err();
    assert!(err.to_string().contains("amount mismatch"), "{err}");

    // An amountless invoice lets the payer pick, which is the maker's
    // choice again once it is in a "pay this" instruction.
    let err = reverse_create_response(invoice_for(None), 99_000)
        .validate_amounts(&reverse_create_request(Some(100_000)), None)
        .unwrap_err();
    assert!(err.to_string().contains("no amount"), "{err}");

    // No invoice at all for a request the maker should have invoiced.
    let err = reverse_create_response(None, 99_000)
        .validate_amounts(&reverse_create_request(Some(100_000)), None)
        .unwrap_err();
    assert!(err.to_string().contains("no invoice"), "{err}");

    // Checked arithmetic: a request amount that does not fit in msat.
    assert!(reverse_create_response(invoice_for(Some(100_000)), 99_000)
        .validate_amounts(&reverse_create_request(Some(u64::MAX)), None)
        .is_err());
    assert!(reverse_create_response(invoice_for(Some(100_000)), 99_000)
        .validate_amounts(&reverse_create_request(Some(0)), None)
        .is_err());

    // A request that brought its own invoice has nothing to bind here.
    reverse_create_response(invoice_for(Some(1_000_000)), 99_000)
        .validate_amounts(&reverse_create_request(None), None)
        .unwrap();
}

/// With the accepted rate card, the payout must clear the floor the card
/// implies — a floor, so a cheaper maker passes.
#[test]
fn reverse_payout_is_bounded_by_the_accepted_pair_card() {
    use lightning_invoice::Currency as LnCurrency;
    let hash = sha256::Hash::hash(&[9u8; 32]);
    let invoice = Some(signed_invoice(LnCurrency::Regtest, Some(100_000_000), hash));
    let pair: ReversePair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 1.0,
        "limits": { "maximal": 25_000_000, "minimal": 10_000 },
        "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
    }))
    .unwrap();
    // 100_000 - 500 (0.5%) - 300 - 200 = 99_000.
    let request = reverse_create_request(Some(100_000));
    reverse_create_response(invoice.clone(), 99_000)
        .validate_amounts(&request, Some(&pair))
        .unwrap();
    reverse_create_response(invoice.clone(), 99_500)
        .validate_amounts(&request, Some(&pair))
        .unwrap();
    let err = reverse_create_response(invoice, 98_999)
        .validate_amounts(&request, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("below"), "{err}");
}

/// With `onchainAmount` the maker picks the invoice: the payout has to be
/// exactly what was asked, and the card bounds what it may invoice.
#[test]
fn reverse_onchain_amount_is_locked_exactly_and_bounds_the_invoice() {
    use lightning_invoice::Currency as LnCurrency;
    let hash = sha256::Hash::hash(&[9u8; 32]);
    let invoice_for = |sat: u64| Some(signed_invoice(LnCurrency::Regtest, Some(sat * 1_000), hash));
    let pair: ReversePair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 1.0,
        "limits": { "maximal": 25_000_000, "minimal": 10_000 },
        "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
    }))
    .unwrap();
    let request = CreateReverseRequest {
        onchain_amount: Some(99_000),
        ..reverse_create_request(None)
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap()["onchainAmount"],
        99_000
    );

    // 99_000 + 0.5% of 100_000 + 500 = 100_000 is the most it costs.
    for invoice in [99_990, 100_000] {
        reverse_create_response(invoice_for(invoice), 99_000)
            .validate_amounts(&request, Some(&pair))
            .unwrap();
    }
    let err = reverse_create_response(invoice_for(100_001), 99_000)
        .validate_amounts(&request, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("above"), "{err}");

    // Without the accepted card nothing bounds the invoice.
    let err = reverse_create_response(invoice_for(100_000), 99_000)
        .validate_amounts(&request, None)
        .unwrap_err();
    assert!(err.to_string().contains("pair card"), "{err}");

    // Exactly the amount asked, not more and not less.
    for payout in [98_999, 99_001] {
        let err = reverse_create_response(invoice_for(100_000), payout)
            .validate_amounts(&request, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("mismatch"), "{err}");
    }

    // The payer still needs an invoice with an amount to pay.
    let err = reverse_create_response(None, 99_000)
        .validate_amounts(&request, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("no invoice"), "{err}");
    let err = reverse_create_response(
        Some(signed_invoice(LnCurrency::Regtest, None, hash)),
        99_000,
    )
    .validate_amounts(&request, Some(&pair))
    .unwrap_err();
    assert!(err.to_string().contains("no amount"), "{err}");

    // One amount, never both, never zero.
    let both = CreateReverseRequest {
        invoice_amount: Some(100_000),
        ..request.clone()
    };
    assert!(reverse_create_response(invoice_for(100_000), 99_000)
        .validate_amounts(&both, Some(&pair))
        .is_err());
    let zero = CreateReverseRequest {
        onchain_amount: Some(0),
        ..reverse_create_request(None)
    };
    assert!(reverse_create_response(invoice_for(100_000), 0)
        .validate_amounts(&zero, Some(&pair))
        .is_err());
}

fn maker_quote_response(from: u64, to: u64) -> MakerQuoteResponse {
    serde_json::from_value(serde_json::json!({
        "pairId": "BTC@LN/BTC@L1",
        "fromAmount": from,
        "toAmount": to,
        "grossOutput": to + 683,
        "fees": { "protocol": 0, "network": 180, "swap": 503, "total": 683 },
        "rate": 1.0,
        "hash": "h",
        "validUntil": 1_800_000_000,
    }))
    .unwrap()
}

#[test]
fn maker_quote_request_sends_exactly_one_amount() {
    let to = MakerQuoteRequest::to_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 100_000);
    assert_eq!(
        serde_json::to_value(&to).unwrap(),
        serde_json::json!({
            "swapType": "reverse",
            "pairId": "BTC@LN/BTC@L1",
            "toAmount": 100_000,
        })
    );
    let from = MakerQuoteRequest::from_amount(QuoteSwapType::Submarine, "BTC@L1/BTC@LN", 5_000);
    assert_eq!(
        serde_json::to_value(&from).unwrap(),
        serde_json::json!({
            "swapType": "submarine",
            "pairId": "BTC@L1/BTC@LN",
            "fromAmount": 5_000,
        })
    );
    for bad in [
        MakerQuoteRequest {
            from_amount: Some(1),
            ..to.clone()
        },
        MakerQuoteRequest {
            to_amount: None,
            ..to.clone()
        },
        MakerQuoteRequest::to_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 0),
    ] {
        assert!(bad.fixed_amount().is_err(), "{bad:?}");
    }
}

#[test]
fn maker_quote_answer_must_keep_the_fixed_amount_and_add_up() {
    let to = MakerQuoteRequest::to_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 100_000);
    maker_quote_response(100_683, 100_000)
        .validate(&to)
        .unwrap();
    let err = maker_quote_response(100_683, 99_999)
        .validate(&to)
        .unwrap_err();
    assert!(err.to_string().contains("toAmount mismatch"), "{err}");

    let from = MakerQuoteRequest::from_amount(QuoteSwapType::Reverse, "BTC@LN/BTC@L1", 100_683);
    maker_quote_response(100_683, 100_000)
        .validate(&from)
        .unwrap();
    let err = maker_quote_response(100_684, 100_000)
        .validate(&from)
        .unwrap_err();
    assert!(err.to_string().contains("fromAmount mismatch"), "{err}");

    let mut other_pair = maker_quote_response(100_683, 100_000);
    other_pair.pair_id = "BTC@LN/L-BTC@LIQUID".into();
    assert!(other_pair.validate(&to).is_err());

    let mut short_total = maker_quote_response(100_683, 100_000);
    short_total.fees.total = 600;
    assert!(short_total.validate(&to).is_err());

    let mut inflated_gross = maker_quote_response(100_683, 100_000);
    inflated_gross.gross_output += 1;
    assert!(inflated_gross.validate(&to).is_err());
}

#[test]
fn accepted_pair_requires_the_pinned_hash() {
    let pairs: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
        "BTC": { "BTC": {
            "hash": "h1",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
        }},
    }))
    .unwrap();
    assert!(pairs.accepted("BTC", "BTC", None).unwrap().is_none());
    assert_eq!(
        pairs
            .accepted("BTC", "BTC", Some("h1"))
            .unwrap()
            .unwrap()
            .hash,
        "h1"
    );
    assert!(pairs.accepted("BTC", "BTC", Some("h2")).is_err());
    assert!(pairs.accepted("BTC", "L-BTC", Some("h1")).is_err());
}

#[test]
fn retained_pair_card_keeps_its_terms_for_its_hash() {
    let first: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
        "BTC": { "BTC": {
            "hash": "h1",
            "rate": 1.0,
            "limits": { "maximal": 25_000_000, "minimal": 10_000 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
        }},
    }))
    .unwrap();
    let mut retained = RetainedPairCards::default();
    retained.remember_reverse(&first).unwrap();
    retained.remember_reverse(&first).unwrap();
    assert!(RetainedPairCards::accepted(
        &retained.reverse,
        "BTC",
        "BTC",
        Some("unknown"),
        "reverse",
    )
    .is_err());
    assert_eq!(
        RetainedPairCards::accepted(&retained.reverse, "BTC", "BTC", Some("h1"), "reverse")
            .unwrap()
            .unwrap()
            .rate,
        1.0
    );

    let changed: GetReversePairsResponse = serde_json::from_value(serde_json::json!({
        "BTC": { "BTC": {
            "hash": "h1",
            "rate": 0.5,
            "limits": { "maximal": 25_000_000, "minimal": 10_000 },
            "fees": { "percentage": 2.0, "minerFees": { "lockup": 300, "claim": 200 } },
        }},
    }))
    .unwrap();
    retained.remember_reverse(&changed).unwrap();
    let err = RetainedPairCards::accepted(&retained.reverse, "BTC", "BTC", Some("h1"), "reverse")
        .unwrap_err();
    assert!(err.to_string().contains("different reverse pair cards"));
    assert!(
        RetainedPairCards::accepted(&retained.reverse, "BTC", "BTC", None, "reverse")
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_retained_pair_card_follows_live_limits_and_miner_fees() {
    let limits = serde_json::json!({ "maximal": 9_000, "minimal": 1_000, "maximalZeroConf": 0 });
    let moved = serde_json::json!({ "maximal": 8_000, "minimal": 2_000, "maximalZeroConf": 5 });
    let user = serde_json::json!({ "lockup": 3, "claim": 4 });
    let submarine = |limits: &serde_json::Value, miner: u64, percentage: f64| {
        serde_json::from_value::<GetSubmarinePairsResponse>(serde_json::json!({
            "BTC": { "BTC": { "hash": "h", "rate": 1.0, "limits": limits,
                "fees": { "percentage": percentage, "minerFees": miner } } },
        }))
        .unwrap()
    };
    let reverse = |limits: &serde_json::Value, miner: u64, percentage: f64| {
        serde_json::from_value::<GetReversePairsResponse>(serde_json::json!({
            "BTC": { "BTC": { "hash": "h", "rate": 1.0, "limits": limits,
                "fees": { "percentage": percentage,
                    "minerFees": { "lockup": miner, "claim": 4 } } } },
        }))
        .unwrap()
    };
    let chain = |limits: &serde_json::Value, miner: u64, percentage: f64| {
        serde_json::from_value::<GetChainPairsResponse>(serde_json::json!({
            "BTC": { "BTC": { "hash": "h", "rate": 1.0, "limits": limits,
                "fees": { "percentage": percentage,
                    "minerFees": { "server": miner, "user": user } } } },
        }))
        .unwrap()
    };
    let mut retained = RetainedPairCards::default();
    macro_rules! check {
        ($cards:ident, $remember:ident, $miner:expr) => {{
            let get = |retained: &RetainedPairCards| {
                RetainedPairCards::accepted(&retained.$cards, "BTC", "BTC", Some("h"), "k")
            };
            retained.$remember(&$cards(&limits, 100, 0.5)).unwrap();
            retained.$remember(&$cards(&moved, 250, 0.5)).unwrap();
            let card = get(&retained).unwrap().unwrap();
            assert_eq!(card.limits.maximal, 8_000);
            assert_eq!(card.limits.minimal, 2_000);
            assert_eq!($miner(&card.fees.miner_fees), 250);
            // Other terms under the hash stay refused, also once the
            // first ones are back.
            retained.$remember(&$cards(&moved, 250, 0.6)).unwrap();
            assert!(get(&retained).is_err());
            retained.$remember(&$cards(&limits, 100, 0.5)).unwrap();
            assert!(get(&retained).is_err());
        }};
    }
    check!(submarine, remember_submarine, |fee: &u64| *fee);
    check!(reverse, remember_reverse, |fee: &PairMinerFees| fee.lockup);
    check!(chain, remember_chain, |fee: &ChainMinerFees| fee.server);
}

#[test]
fn retained_pair_cards_drop_the_ones_not_served_for_longest() {
    let card = |hash: String| {
        serde_json::json!({
            "hash": hash,
            "rate": 1.0,
            "limits": { "maximal": 9_000, "minimal": 1_000 },
            "fees": { "percentage": 0.5, "minerFees": { "lockup": 1, "claim": 1 } },
        })
    };
    let parse = |pairs| serde_json::from_value::<GetReversePairsResponse>(pairs).unwrap();
    let mut retained = RetainedPairCards::default();
    // One route's price moves on every read, the other's never does.
    let reads = 3 * MAX_RETAINED_CARDS_PER_ROUTE;
    for n in 0..reads {
        let pairs = serde_json::json!({
            "BTC": { "L-USDT": card(format!("h{n}")), "BTC": card("still".into()) },
        });
        retained.remember_reverse(&parse(pairs)).unwrap();
    }
    assert_eq!(retained.reverse.len(), MAX_RETAINED_CARDS_PER_ROUTE + 1);
    let get = |to: &str, hash: &str| {
        RetainedPairCards::accepted(&retained.reverse, "BTC", to, Some(hash), "reverse")
    };
    assert!(get("BTC", "still").is_ok());
    assert!(get("L-USDT", &format!("h{}", reads - 1)).is_ok());
    assert!(get(
        "L-USDT",
        &format!("h{}", reads - MAX_RETAINED_CARDS_PER_ROUTE)
    )
    .is_ok());
    assert!(get("L-USDT", "h0").is_err());

    // Invented routes are refused and push no card out.
    let flood: serde_json::Map<_, _> = (0..MAX_RETAINED_ROUTES)
        .map(|n| (format!("T{n}"), card(format!("f{n}"))))
        .collect();
    let flood = parse(serde_json::json!({ "BTC": flood }));
    assert!(retained.remember_reverse(&flood).is_err());
    assert_eq!(retained.reverse.len(), MAX_RETAINED_CARDS_PER_ROUTE + 1);
}

#[test]
fn reverse_supplied_invoice_is_bounded_by_the_accepted_pair_card() {
    use lightning_invoice::Currency as LnCurrency;
    let hash = sha256::Hash::hash(&[9u8; 32]);
    let invoice = signed_invoice(LnCurrency::Regtest, Some(100_000_000), hash);
    let pair: ReversePair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 1.0,
        "limits": { "maximal": 25_000_000, "minimal": 10_000 },
        "fees": { "percentage": 0.5, "minerFees": { "lockup": 300, "claim": 200 } },
    }))
    .unwrap();
    let mut request = reverse_create_request(None);
    request.invoice = Some(invoice.clone());
    reverse_create_response(Some(invoice.clone()), 99_000)
        .validate_amounts(&request, Some(&pair))
        .unwrap();
    let err = reverse_create_response(Some(invoice.clone()), 1)
        .validate_amounts(&request, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("below"), "{err}");
    // Without an accepted pair the response is a fresh quote.
    reverse_create_response(Some(invoice), 1)
        .validate_amounts(&request, None)
        .unwrap();
}

fn submarine_response(expected_amount: u64, bip21: &str) -> CreateSubmarineResponse {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/lusdt-v1/wire-contract.json"
    ))
    .unwrap();
    let mut wire = fixture["create"]["submarine"]["response"].clone();
    wire["expectedAmount"] = serde_json::json!(expected_amount);
    wire["bip21"] = serde_json::json!(bip21);
    serde_json::from_value(wire).unwrap()
}

#[test]
fn submarine_amount_is_bounded_by_the_invoice_and_accepted_pair() {
    use lightning_invoice::Currency as LnCurrency;
    let invoice = signed_invoice(
        LnCurrency::Regtest,
        Some(100_000_000),
        sha256::Hash::hash(&[3u8; 32]),
    );
    let pair: SubmarinePair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 1.0,
        "limits": { "maximal": 25_000_000, "minimal": 1_000, "maximalZeroConf": 0 },
        "fees": { "percentage": 0.1, "minerFees": 500 },
    }))
    .unwrap();
    // 100_000 + 101 (0.1% of the gross 100_601) + 500.
    let address = submarine_response(0, "").address;
    submarine_response(100_600, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap();
    submarine_response(100_601, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap();
    let err = submarine_response(100_602, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("above"), "{err}");
    assert!(submarine_response(0, "")
        .validate_amounts(&invoice, None)
        .is_err());
    // The same inflated amount is a fresh quote without an accepted pair.
    submarine_response(100_602, "")
        .validate_amounts(&invoice, None)
        .unwrap();

    let asset_id = submarine_response(0, "")
        .asset_id
        .expect("the fixture swaps a Liquid asset");
    let agreeing = format!("bitcoin:{address}?amount=0.001006&assetid={asset_id}");
    submarine_response(100_600, &agreeing)
        .validate_amounts(&invoice, Some(&pair))
        .unwrap();
    // A plain L-BTC response carries no assetId, and the maker's bip21
    // names the network's L-BTC asset.
    let mut lbtc = submarine_response(100_600, "");
    lbtc.asset_id = None;
    let lbtc_asset = LiquidChain::LiquidRegtest.bitcoin().to_string();
    lbtc.bip21 = format!("liquidnetwork:{address}?amount=0.001006&assetid={lbtc_asset}");
    lbtc.validate_amounts(&invoice, Some(&pair)).unwrap();
    lbtc.bip21 = format!("liquidnetwork:{address}?amount=0.001006");
    lbtc.validate_amounts(&invoice, Some(&pair)).unwrap();
    for bad in [
        format!(
            "liquidnetwork:{address}?amount=0.001006&assetid={}",
            "ab".repeat(32)
        ),
        format!("bitcoin:{address}?amount=0.001006&assetid={lbtc_asset}"),
    ] {
        lbtc.bip21 = bad.clone();
        assert!(
            lbtc.validate_amounts(&invoice, Some(&pair)).is_err(),
            "{bad}"
        );
    }
    for bad in [
        format!("bitcoin:{address}?amount=0.002"),
        "bitcoin:bcrt1qother?amount=0.001006".to_string(),
        format!("https:{address}?amount=0.001006"),
        format!("bitcoin:{address}?amount=0.001006&amount=0.001006"),
        format!(
            "bitcoin:{address}?amount=0.001006&assetid={}",
            "ab".repeat(32)
        ),
        format!("bitcoin:{address}?amount=0.001006&req-extra=1"),
        format!("bitcoin:{address}?amount=0.001006&req%2Dextra=1"),
        format!("bitcoin:{address}?amount=0.001006&lightning=lnbcrt1"),
        format!("bitcoin:{address}?amoun%74=0.002&amount=0.001006"),
        format!("bitcoin:{address}"),
    ] {
        let err = submarine_response(100_600, &bad)
            .validate_amounts(&invoice, Some(&pair))
            .unwrap_err();
        assert!(err.to_string().contains("bip21"), "{err}");
    }
}

/// A maker-issued invoice for another network is refused before anything
/// is paid, on Bitcoin and on the Liquid network pegged to it alike.
#[test]
fn maker_invoice_must_be_for_the_swap_network() {
    use lightning_invoice::Currency as LnCurrency;
    let preimage = Preimage::from_vec(vec![5u8; 32]).unwrap();
    let regtest = reverse_create_response(
        Some(signed_invoice(
            LnCurrency::Regtest,
            Some(1_000),
            preimage.sha256,
        )),
        1,
    );
    let mainnet = reverse_create_response(
        Some(signed_invoice(
            LnCurrency::Bitcoin,
            Some(1_000),
            preimage.sha256,
        )),
        1,
    );
    let bitcoin_regtest = Chain::Bitcoin(BitcoinChain::BitcoinRegtest);
    let liquid_regtest = Chain::Liquid(crate::network::LiquidChain::LiquidRegtest);

    regtest
        .validate_invoice(&preimage, bitcoin_regtest)
        .unwrap();
    regtest.validate_invoice(&preimage, liquid_regtest).unwrap();
    let err = mainnet
        .validate_invoice(&preimage, bitcoin_regtest)
        .unwrap_err();
    assert!(err.to_string().contains("network"), "{err}");
    assert!(mainnet.validate_invoice(&preimage, liquid_regtest).is_err());
    mainnet
        .validate_invoice(&preimage, Chain::Bitcoin(BitcoinChain::Bitcoin))
        .unwrap();
    // The hash check still comes first.
    let other = Preimage::from_vec(vec![6u8; 32]).unwrap();
    assert!(regtest.validate_invoice(&other, bitcoin_regtest).is_err());
}

#[test]
fn submarine_internal_hop_is_optional_and_round_trips() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/lusdt-v1/wire-contract.json"
    ))
    .unwrap();
    let mut wire = fixture["create"]["submarine"]["response"].clone();
    let legacy: CreateSubmarineResponse = serde_json::from_value(wire.clone()).unwrap();
    assert!(legacy.internal_hop.is_none());
    assert!(serde_json::to_value(legacy)
        .unwrap()
        .get("internalHop")
        .is_none());
    wire["internalHop"] = serde_json::json!({"payeeId": "recipient-123"});
    let current: CreateSubmarineResponse = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(
        current.internal_hop.as_ref().unwrap().payee_id,
        "recipient-123"
    );
    assert_eq!(
        serde_json::to_value(current).unwrap()["internalHop"],
        wire["internalHop"]
    );
}

#[test]
fn reverse_invoice_uses_source_network_for_liquid_testnet() {
    use crate::network::LiquidChain;
    use lightning_invoice::Currency as LnCurrency;
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/lusdt-v1/wire-contract.json"
    ))
    .unwrap();
    let request = &fixture["create"]["reverse"]["request"];
    let preimage = Preimage::from_sha256_str(request["preimageHash"].as_str().unwrap()).unwrap();
    let key = PublicKey::from_str(request["claimPublicKey"].as_str().unwrap()).unwrap();
    let mut response: CreateReverseResponse =
        serde_json::from_value(fixture["create"]["reverse"]["response"].clone()).unwrap();
    let liquid = LiquidChain::LiquidTestnet;
    response.fee_asset_id = Some(liquid.bitcoin().to_string());
    let script = LiquidSwapScript::reverse_from_swap_resp(&response, key).unwrap();
    response.lockup_address = script.to_address(liquid).unwrap().to_string();
    let assets = LiquidAssetContext::from_asset_ids(
        response.asset_id.as_deref(),
        response.fee_asset_id.as_deref(),
    )
    .unwrap();
    let source = Chain::Bitcoin(BitcoinChain::BitcoinSignet);
    let destination = Chain::Liquid(liquid);
    response.invoice = Some(signed_invoice(
        LnCurrency::Signet,
        Some(1_000),
        preimage.sha256,
    ));
    response
        .validate_with_source_and_asset_context(
            &preimage,
            &key,
            source,
            destination,
            Some(Currency::LUsdt),
            assets,
        )
        .unwrap();
    response.invoice = Some(signed_invoice(
        LnCurrency::BitcoinTestnet,
        Some(1_000),
        preimage.sha256,
    ));
    let error = response
        .validate_with_source_and_asset_context(
            &preimage,
            &key,
            source,
            destination,
            Some(Currency::LUsdt),
            assets,
        )
        .unwrap_err();
    assert!(error.message().contains("network"), "{error}");
}

/// Whichever leg the request fixed must come back exactly as requested;
/// the later lockup checks only enforce what the response says.
#[test]
fn chain_amounts_must_match_the_request() {
    chain_create_response(60_000, 59_000)
        .validate_amounts(&chain_create_request(Some(60_000), None), None)
        .unwrap();
    // The response asks the caller to lock ten times the request.
    let err = chain_create_response(600_000, 59_000)
        .validate_amounts(&chain_create_request(Some(60_000), None), None)
        .unwrap_err();
    assert!(err.to_string().contains("lockup amount mismatch"), "{err}");

    chain_create_response(61_000, 60_000)
        .validate_amounts(&chain_create_request(None, Some(60_000)), None)
        .unwrap();
    // The response promises a fraction of the requested payout.
    let err = chain_create_response(61_000, 6_000)
        .validate_amounts(&chain_create_request(None, Some(60_000)), None)
        .unwrap_err();
    assert!(err.to_string().contains("claim amount mismatch"), "{err}");

    // Both fixed, both must hold.
    chain_create_response(61_000, 60_000)
        .validate_amounts(&chain_create_request(Some(61_000), Some(60_000)), None)
        .unwrap();
    assert!(chain_create_response(61_000, 60_000)
        .validate_amounts(&chain_create_request(Some(61_000), Some(60_001)), None)
        .is_err());

    // Neither fixed: no binding, but never a zero leg.
    chain_create_response(61_000, 60_000)
        .validate_amounts(&chain_create_request(None, None), None)
        .unwrap();
    assert!(chain_create_response(0, 60_000)
        .validate_amounts(&chain_create_request(None, None), None)
        .is_err());
    assert!(chain_create_response(61_000, 0)
        .validate_amounts(&chain_create_request(None, Some(0)), None)
        .is_err());
}

#[test]
fn a_chain_lockup_bip21_must_agree_with_the_lockup_leg() {
    let request = chain_create_request(Some(60_000), None);
    let mut response = chain_create_response(60_000, 59_000);
    let address = response.lockup_details.lockup_address.clone();
    let mut check = |bip21: String| {
        response.lockup_details.bip21 = Some(bip21);
        response.validate_amounts(&request, None)
    };
    check(format!("bitcoin:{address}?amount=0.0006&label=swap")).unwrap();
    for bad in [
        format!("bitcoin:{address}?amount=0.006"),
        "bitcoin:bcrt1qother?amount=0.0006".to_string(),
        format!("bitcoin:{address}"),
    ] {
        let err = check(bad).unwrap_err();
        assert!(err.to_string().contains("Chain swap bip21"), "{err}");
    }
}

/// The leg the maker computes is bounded by the accepted rate card.
#[test]
fn chain_computed_leg_is_bounded_by_the_accepted_pair_card() {
    let pair: ChainPair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 1.0,
        "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
        "fees": {
            "percentage": 0.1,
            "minerFees": { "server": 100, "user": { "lockup": 200, "claim": 300 } },
        },
    }))
    .unwrap();
    // total(100_000) = 100 (0.1%) + 300 + 200 + 100 = 700.
    let user_fixed = chain_create_request(Some(100_000), None);
    chain_create_response(100_000, 99_300)
        .validate_amounts(&user_fixed, Some(&pair))
        .unwrap();
    chain_create_response(100_000, 99_800)
        .validate_amounts(&user_fixed, Some(&pair))
        .unwrap();
    let err = chain_create_response(100_000, 99_299)
        .validate_amounts(&user_fixed, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("below"), "{err}");

    // 100_000 + 101 (0.1% of the gross 100_701) + 600.
    let server_fixed = chain_create_request(None, Some(100_000));
    chain_create_response(100_701, 100_000)
        .validate_amounts(&server_fixed, Some(&pair))
        .unwrap();
    chain_create_response(100_200, 100_000)
        .validate_amounts(&server_fixed, Some(&pair))
        .unwrap();
    let err = chain_create_response(100_702, 100_000)
        .validate_amounts(&server_fixed, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("above"), "{err}");

    // An unusable rate is an error, not a pass.
    let mut broken = pair.clone();
    broken.rate = 0.0;
    assert!(chain_create_response(100_000, 99_300)
        .validate_amounts(&user_fixed, Some(&broken))
        .is_err());
}

/// Fees are in the payout's units, so on an asset pair they are added to
/// the payout before converting back at the rate.
#[test]
fn maximum_funding_converts_the_fees_with_the_payout() {
    // USDT-RGB@L1/BTC@LN: 0.65% + 1000 sat on a 27_455 sat invoice. The
    // maker asks for 21_004_201 units of the asset for a gross 28_641 sat.
    let fees = |amount: u64| ((0.65 / 100.0) * amount as f64).ceil() as u64 + 1_000;
    let maximum = maximum_funding(27_455, 0.001_363_584_3, fees).unwrap();
    assert_eq!(maximum, 21_004_937);
    assert!(maximum >= 21_004_201);

    // Rate 1.0 keeps the payout's own units: 100_000 + 101 + 500.
    let fees = |amount: u64| ((0.1 / 100.0) * amount as f64).ceil() as u64 + 500;
    assert_eq!(maximum_funding(100_000, 1.0, fees).unwrap(), 100_601);
    // No fees, no slack.
    assert_eq!(maximum_funding(100_000, 1.0, |_| 0).unwrap(), 100_000);

    // Fees that never leave a payout are an error, not a bound.
    assert!(maximum_funding(100_000, 1.0, |amount| amount).is_err());
    assert!(maximum_funding(100_000, 1.0, |_| u64::MAX).is_err());
    assert!(maximum_funding(u64::MAX, 1.0, |_| 0).is_err());
    assert!(maximum_funding(u64::MAX / 2, 1e-9, |_| 0).is_err());
    assert!(maximum_funding(100_000, 0.0, |_| 0).is_err());
}

#[test]
fn minimum_payout_refuses_fees_that_take_the_whole_payout() {
    // BTC → L-USDT at 37_245.5 units per sat and the inverse direction:
    // the card's fees come off the converted payout either way.
    let fees = |amount: u64| ((0.5 / 100.0) * amount as f64).ceil() as u64 + 1_000;
    assert_eq!(
        minimum_payout(100_000, 37_245.5, fees).unwrap(),
        3_705_926_250
    );
    assert_eq!(
        minimum_payout(3_724_550_000, 1.0 / 37_245.5, fees).unwrap(),
        98_500
    );

    // A percentage of 100 or more would floor the payout at zero and
    // accept any claim amount; so would fees that saturate.
    let card = |percentage: f64| ReverseFees {
        percentage,
        miner_fees: PairMinerFees {
            lockup: 0,
            claim: 0,
        },
        partner_percentage: None,
    };
    for percentage in [100.0, 150.0, f64::INFINITY] {
        let fees = card(percentage);
        assert!(minimum_payout(100_000, 1.0, |a| fees.total(a)).is_err());
    }
    let saturating = ReverseFees {
        percentage: 1.0,
        miner_fees: PairMinerFees {
            lockup: u64::MAX,
            claim: u64::MAX,
        },
        partner_percentage: None,
    };
    assert_eq!(saturating.total(100_000), u64::MAX);
    assert!(minimum_payout(100_000, 1.0, |a| saturating.total(a)).is_err());
    assert!(minimum_payout(100_000, 1.0, |amount| amount).is_err());
}

#[test]
fn submarine_asset_amount_is_bounded_in_the_asset_units() {
    use lightning_invoice::Currency as LnCurrency;
    let invoice = signed_invoice(
        LnCurrency::Regtest,
        Some(27_455_000),
        sha256::Hash::hash(&[4u8; 32]),
    );
    let pair: SubmarinePair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 0.001_363_584_3,
        "limits": { "maximal": 869_811_463, "minimal": 10_000_000, "maximalZeroConf": 0 },
        "fees": { "percentage": 0.65, "minerFees": 1_000 },
    }))
    .unwrap();
    submarine_response(21_004_201, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap();
    submarine_response(21_004_937, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap();
    let err = submarine_response(21_004_938, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("above"), "{err}");

    // L-USDT@LIQUID/BTC@LN: 0.45% + 500 sat. The maker asks for
    // 2_061_500_108 units for a gross 28_081 sat.
    let pair: SubmarinePair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 1.362_163_402_254_021_9e-5,
        "limits": { "maximal": 86_713_972_645_u64, "minimal": 1_000_000_000, "maximalZeroConf": 0 },
        "fees": { "percentage": 0.45, "minerFees": 500 },
    }))
    .unwrap();
    submarine_response(2_061_500_108, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap();
    let err = submarine_response(2_061_573_522, "")
        .validate_amounts(&invoice, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("above"), "{err}");
}

#[test]
fn chain_asset_lockup_is_bounded_in_the_lockup_units() {
    // BTC@L1/L-USDT@LIQUID: the server fee is in L-USDT units.
    let pair: ChainPair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 73_090.236_45,
        "limits": { "maximal": 34_353_757, "minimal": 50_000, "maximalZeroConf": 0 },
        "fees": {
            "percentage": 0.5,
            "minerFees": { "server": 91_362_796, "user": { "lockup": 200, "claim": 100 } },
        },
    }))
    .unwrap();
    let server_fixed = chain_create_request(None, Some(2_000_000_000));
    // The maker asks for 28_758 sat.
    chain_create_response(28_758, 2_000_000_000)
        .validate_amounts(&server_fixed, Some(&pair))
        .unwrap();
    let err = chain_create_response(28_760, 2_000_000_000)
        .validate_amounts(&server_fixed, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("above"), "{err}");
}

/// The claim floor charges the card's fee on the converted payout. A
/// percentage of the lock amount, subtracted in claim units, rejects a
/// payout the card allows. Rate 1 is covered by the pair-card test above.
#[test]
fn chain_cross_asset_claim_uses_the_payout_fee() {
    let pair: ChainPair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 74_491.0,
        "limits": { "maximal": 25_000_000, "minimal": 10_000, "maximalZeroConf": 0 },
        "fees": {
            "percentage": 0.5,
            "minerFees": { "server": 93_055_417, "user": { "lockup": 0, "claim": 0 } },
        },
    }))
    .unwrap();
    // floor(50_000 × 74_491) − total(that payout)
    // = 3_724_550_000 − (18_622_750 + 93_055_417) = 3_612_871_833.
    // Charging total(50_000) instead leaves the floor at 3_631_494_333.
    let request = chain_create_request(Some(50_000), None);
    let claim = 3_612_871_833;
    chain_create_response(50_000, claim)
        .validate_amounts(&request, Some(&pair))
        .unwrap();
    chain_create_response(50_000, claim + 1)
        .validate_amounts(&request, Some(&pair))
        .unwrap();
    let err = chain_create_response(50_000, claim - 1)
        .validate_amounts(&request, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("below"), "{err}");
    assert!(err.to_string().contains(&claim.to_string()), "{err}");
}

/// LN → L-USDT uses the same payout floor: the percentage is of the
/// converted on-chain amount, and the miner fees are already in it.
#[test]
fn reverse_cross_asset_payout_uses_the_payout_fee() {
    use lightning_invoice::Currency as LnCurrency;
    let hash = sha256::Hash::hash(&[9u8; 32]);
    let invoice = Some(signed_invoice(LnCurrency::Regtest, Some(100_000_000), hash));
    let pair: ReversePair = serde_json::from_value(serde_json::json!({
        "hash": "h",
        "rate": 100_000.0,
        "limits": { "maximal": 25_000_000_000u64, "minimal": 1 },
        "fees": { "percentage": 0.5, "minerFees": { "lockup": 1_000, "claim": 200 } },
    }))
    .unwrap();
    // floor(100_000 × 100_000) − ceil(0.5% × 10_000_000_000) − 1_200
    // = 9_949_998_800.
    let request = reverse_create_request(Some(100_000));
    let payout = 9_949_998_800;
    reverse_create_response(invoice.clone(), payout)
        .validate_amounts(&request, Some(&pair))
        .unwrap();
    let err = reverse_create_response(invoice, payout - 1)
        .validate_amounts(&request, Some(&pair))
        .unwrap_err();
    assert!(err.to_string().contains("below"), "{err}");
}

/// The maker emits `transaction.refunded` and `transaction.refunded.confirmed`
/// when it reclaims its own lockup. `.mempool` is not emitted and still parses.
/// A status string the enums do not know stays a string on the swap response.
#[test]
fn maker_reclaim_states_parse_and_unknown_status_strings_still_do() {
    for wire in [
        "transaction.refunded",
        "transaction.refunded.confirmed",
        "transaction.refunded.mempool",
    ] {
        assert_eq!(ChainSwapStates::from_str(wire).unwrap().to_string(), wire);
        assert_eq!(RevSwapStates::from_str(wire).unwrap().to_string(), wire);
        let quoted = format!("\"{wire}\"");
        assert_eq!(
            serde_json::from_str::<ChainSwapStates>(&quoted)
                .unwrap()
                .to_string(),
            wire
        );
        assert_eq!(
            serde_json::from_str::<RevSwapStates>(&quoted)
                .unwrap()
                .to_string(),
            wire
        );
    }
    assert!(ChainSwapStates::from_str("transaction.refunded.elsewhere").is_err());
    assert!(RevSwapStates::from_str("transaction.refunded.elsewhere").is_err());
    let known: GetSwapResponse =
        serde_json::from_str(r#"{"status":"transaction.refunded.confirmed"}"#).unwrap();
    assert_eq!(known.status, "transaction.refunded.confirmed");
    let unknown: GetSwapResponse =
        serde_json::from_str(r#"{"status":"transaction.refunded.elsewhere"}"#).unwrap();
    assert_eq!(unknown.status, "transaction.refunded.elsewhere");
}

/// Every create response must keep the maker's per-swap taker credential.
///
/// The three response structs did not model `swapAuth`, so serde dropped
/// it. It is issued exactly once, nothing re-issues it, and it is the only
/// thing that can accept a chain re-quote — so dropping it left the swap
/// with no path but its refund.
#[test]
fn create_responses_keep_the_swap_auth_credential() {
    let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

    let chain: CreateChainResponse =
        serde_json::from_value(chain_create_response_json(Some(auth))).unwrap();
    assert_eq!(chain.swap_auth.as_deref(), Some(auth));
    // Round-trips out under the wire name, so a caller that persists the
    // response as JSON keeps the credential.
    assert_eq!(serde_json::to_value(&chain).unwrap()["swapAuth"], auth);

    let reverse: CreateReverseResponse = serde_json::from_value(serde_json::json!({
        "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
        "invoice": "lnbcrt1",
        "swapTree": {
            "claimLeaf": {"output": "00", "version": 196},
            "refundLeaf": {"output": "01", "version": 196},
        },
        "lockupAddress": "bcrt1qlockup",
        "refundPublicKey":
            "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
        "timeoutBlockHeight": 200,
        "onchainAmount": 100_000,
        "swapAuth": auth,
    }))
    .unwrap();
    assert_eq!(reverse.swap_auth.as_deref(), Some(auth));

    let submarine: CreateSubmarineResponse = serde_json::from_value(serde_json::json!({
        "acceptZeroConf": false,
        "address": "bcrt1qlockup",
        "bip21": "bitcoin:bcrt1qlockup?amount=0.001",
        "claimPublicKey":
            "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
        "expectedAmount": 100_000,
        "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
        "swapTree": {
            "claimLeaf": {"output": "00", "version": 196},
            "refundLeaf": {"output": "01", "version": 196},
        },
        "timeoutBlockHeight": 200,
        "swapAuth": auth,
    }))
    .unwrap();
    assert_eq!(submarine.swap_auth.as_deref(), Some(auth));

    // A maker that issues none — upstream Boltz declares no auth on the
    // accept route — must still parse, and must not gain a null key on the
    // way back out.
    let boltz: CreateReverseResponse = serde_json::from_value(serde_json::json!({
        "id": "01KZZYB138E7C3HZX7Q1YBGAQG",
        "invoice": "lnbcrt1",
        "swapTree": {
            "claimLeaf": {"output": "00", "version": 196},
            "refundLeaf": {"output": "01", "version": 196},
        },
        "lockupAddress": "bcrt1qlockup",
        "refundPublicKey":
            "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2",
        "timeoutBlockHeight": 200,
        "onchainAmount": 100_000,
    }))
    .unwrap();
    assert!(boltz.swap_auth.is_none());
    assert!(serde_json::to_value(&boltz)
        .unwrap()
        .get("swapAuth")
        .is_none());
}

/// The credential must reach the maker in the header it reads, and only
/// when the caller has one.
///
/// A request that silently went out without it would come back
/// `401 invalid_swap_auth`, which is indistinguishable from a wrong
/// credential.
#[test]
fn swap_auth_travels_in_the_header_the_maker_reads() {
    let client = BoltzApiClientV2::new(BOLTZ_REGTEST.to_string(), None).unwrap();
    let url = format!("{BOLTZ_REGTEST}/swap/chain/some-id/quote");
    let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

    // Pinned to the literal the maker matches on, not to the constant the
    // code writes with: reading the name back out of `SWAP_AUTH_HEADER`
    // would pass under any rename, and a renamed header is exactly the
    // `401` this whole change exists to avoid.
    assert_eq!(SWAP_AUTH_HEADER, "X-Swap-Auth");

    let with_auth =
        BoltzApiClientV2::maybe_add_swap_auth(client.http_client.post(&url), Some(auth))
            .unwrap()
            .build()
            .unwrap();
    assert_eq!(
        with_auth.headers().get("X-Swap-Auth").unwrap(),
        auth,
        "the credential must go out in X-Swap-Auth",
    );

    // No credential means no header at all, not an empty one: an empty
    // value is a *wrong* credential to the maker, not an absent one.
    let without = BoltzApiClientV2::maybe_add_swap_auth(client.http_client.post(&url), None)
        .unwrap()
        .build()
        .unwrap();
    assert!(without.headers().get("X-Swap-Auth").is_none());

    // A value that cannot be a header fails here, naming the credential,
    // rather than as a bare send failure that reads like the maker refused
    // the swap.
    let err =
        BoltzApiClientV2::maybe_add_swap_auth(client.http_client.post(&url), Some("bad\nvalue"))
            .unwrap_err();
    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains(SWAP_AUTH_HEADER)),
        "expected a named credential error, got {err:?}",
    );

    // An empty credential is a well-formed header the maker can only
    // answer `401`, which reads as "wrong credential" — so it fails here
    // instead, saying it is empty.
    let err =
        BoltzApiClientV2::maybe_add_swap_auth(client.http_client.post(&url), Some("")).unwrap_err();
    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains("empty")),
        "expected an empty-credential error, got {err:?}",
    );
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn cooperative_refund_routes_forward_swap_auth_and_preserve_boltz_compatibility() {
    let point = "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2";
    let nonce = musig::PublicNonce::from_str(&format!("{point}{point}")).unwrap();
    let auth = "a1".repeat(32);
    let id = "01KZZYB138E7C3HZX7Q1YBGAQG".to_string();
    for chain in [false, true] {
        for credential in [Some(auth.as_str()), None] {
            let body = serde_json::to_string(
                &json!({"pubNonce": nonce.to_string(), "partialSignature": "00".repeat(32)}),
            )
            .unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .into_bytes();
            let (url, maker) = capture_one_request_answering(response);
            let client = BoltzApiClientV2::new(url, None).unwrap();
            if chain {
                client
                    .get_chain_partial_sig_with_swap_auth(
                        &id,
                        2,
                        &nonce,
                        &"deadbeef".into(),
                        credential,
                    )
                    .await
                    .unwrap();
            } else {
                client
                    .get_submarine_partial_sig_with_swap_auth(
                        &id,
                        2,
                        &nonce,
                        &"deadbeef".into(),
                        credential,
                    )
                    .await
                    .unwrap();
            }
            let request = maker.join().unwrap();
            let lower = request.to_lowercase();
            let kind = if chain { "chain" } else { "submarine" };
            assert!(lower.starts_with(&format!(
                "post /v2/swap/{kind}/{}/refund ",
                id.to_lowercase()
            )));
            assert_eq!(lower.contains("x-swap-auth:"), credential.is_some());
            if credential.is_some() {
                assert!(lower.contains(&format!("x-swap-auth: {auth}")));
            }
            let body: Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body["index"], 2);
            assert_eq!(body["transaction"], "deadbeef");
            assert!(body.get("swapAuth").is_none());
        }
    }
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn rgb_lock_hand_over_routes_carry_swap_auth() {
    use crate::swaps::rgb::RgbLockConsignment;
    let auth = "b2".repeat(32);
    let id = "01KZZYB138E7C3HZX7Q1YBGAQG";
    let lock = RgbLockConsignment {
        consignment: "Y29uc2lnbm1lbnQ=".into(),
        txid: "11".repeat(32),
        vout: 1,
    };

    // Submarine: the maker answers 202 with no body.
    let (url, maker) = capture_one_request_answering(
        b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".to_vec(),
    );
    BoltzApiClientV2::new(url, None)
        .unwrap()
        .post_submarine_rgb_lock(id, &lock, &auth)
        .await
        .unwrap();
    let request = maker.join().unwrap();
    let lower = request.to_lowercase();
    assert!(lower.starts_with(&format!(
        "post /v2/swap/submarine/{}/rgb-lock ",
        id.to_lowercase()
    )));
    assert!(lower.contains(&format!("x-swap-auth: {auth}")));
    let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body, serde_json::to_value(&lock).unwrap());

    // A closed lock is the maker's 409, kept as a status error.
    let reply = r#"{"error":"rgb_lock_closed"}"#;
    let (url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            )
            .into_bytes(),
        );
    let err = BoltzApiClientV2::new(url, None)
        .unwrap()
        .post_submarine_rgb_lock(id, &lock, &auth)
        .await
        .unwrap_err();
    maker.join().unwrap();
    assert!(
        matches!(&err, Error::HTTPStatusNotSuccess(status, body)
                if status.as_u16() == 409 && body["error"] == "rgb_lock_closed"),
        "expected the maker's 409, got {err:?}",
    );

    // Reverse: an authenticated GET returning the consignment.
    let reply = serde_json::to_string(&lock).unwrap();
    let (url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            )
            .into_bytes(),
        );
    let fetched = BoltzApiClientV2::new(url, None)
        .unwrap()
        .get_reverse_rgb_lock(id, &auth)
        .await
        .unwrap();
    assert_eq!(fetched, lock);
    let lower = maker.join().unwrap().to_lowercase();
    assert!(lower.starts_with(&format!(
        "get /v2/swap/reverse/{}/rgb-lock ",
        id.to_lowercase()
    )));
    assert!(lower.contains(&format!("x-swap-auth: {auth}")));

    // Neither route goes out without the credential.
    let client = BoltzApiClientV2::new(BOLTZ_REGTEST.to_string(), None).unwrap();
    assert!(client.post_submarine_rgb_lock(id, &lock, "").await.is_err());
    assert!(client.get_reverse_rgb_lock(id, "").await.is_err());
}

#[test]
fn recovery_signs_the_protocol_message_and_rejects_arbitrary_challenges() {
    use bitcoin::hashes::{Hash, HashEngine};
    let secp = secp256k1::Secp256k1::new();
    let keys = secp256k1::Keypair::from_secret_key(
        &secp,
        &secp256k1::SecretKey::from_slice(&[21; 32]).unwrap(),
    );
    let id = "01KZZYB138E7C3HZX7Q1YBGAQG";
    let mut bytes = [42u8; 72];
    bytes[..8].copy_from_slice(&1_800_000_300i64.to_be_bytes());
    let mut challenge = SwapAuthRecoveryChallenge {
        challenge: hex::encode(bytes),
        expires_at: 1_800_000_300,
    };
    let signature =
        sign_auth_recovery_challenge("https://Maker.Example:443/v2/", id, &challenge, &keys)
            .unwrap();
    let mut engine = sha256::Hash::engine();
    engine.input(b"kaleidoswap/swap-auth-recovery/v2\0https://maker.example/v2\0");
    engine.input(id.as_bytes());
    engine.input(&bytes);
    let message =
        secp256k1::Message::from_digest(sha256::Hash::from_engine(engine).to_byte_array());
    secp.verify_schnorr(
        &secp256k1::schnorr::Signature::from_str(&signature).unwrap(),
        &message,
        &keys.x_only_public_key().0,
    )
    .unwrap();
    assert_eq!(
        hex::encode(message.as_ref()),
        "0b7ccebd9a20f830c738dd75a7e877c989d15e187463c8cd93c7c0563002849f"
    );
    let other =
        sign_auth_recovery_challenge("https://other.example/v2", id, &challenge, &keys).unwrap();
    assert_ne!(other, signature);
    assert!(recovery_identity("http://maker.example/v2").is_none());
    assert!(recovery_identity("https://user@maker.example/v2").is_none());
    challenge.expires_at += 1;
    assert!(
        sign_auth_recovery_challenge("https://Maker.Example:443/v2/", id, &challenge, &keys)
            .is_err()
    );
    challenge.challenge = "00".repeat(32);
    assert!(
        sign_auth_recovery_challenge("https://Maker.Example:443/v2/", id, &challenge, &keys)
            .is_err()
    );
    assert!(validate_recovery_swap_id("../admin").is_err());
    assert!(validate_recovery_swap_id(&id.to_lowercase()).is_err());
}

/// A single-request stand-in for the maker: binds an ephemeral port, hands
/// back the base URL to point a client at, and yields the raw request it
/// received.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn capture_one_request() -> (String, std::thread::JoinHandle<String>) {
    capture_one_request_answering(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
            .to_vec(),
    )
}

/// [`capture_one_request`] with a response of the test's choosing.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn capture_one_request_answering(response: Vec<u8>) -> (String, std::thread::JoinHandle<String>) {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v2", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let read = stream.read(&mut buf).unwrap();
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..read]);
            let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            // Drain the body as well before answering. Closing the socket
            // under bytes the client is still writing reaches `reqwest` as
            // a connection reset rather than as the 200 below.
            let body_len: usize = String::from_utf8_lossy(&raw[..head_end])
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())?
                })
                .unwrap_or(0);
            if raw.len() >= head_end + 4 + body_len {
                break;
            }
        }
        stream.write_all(&response).unwrap();
        stream.flush().unwrap();
        String::from_utf8_lossy(&raw).into_owned()
    });
    (base_url, handle)
}

/// Answers one request per response, each on its own connection, and
/// returns what was sent.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn answer_in_turn(
    responses: Vec<(&'static str, &'static str, String)>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v2", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        responses
            .into_iter()
            .map(|(status, headers, body)| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    let read = stream.read(&mut buf).unwrap();
                    raw.extend_from_slice(&buf[..read]);
                    let text = String::from_utf8_lossy(&raw).to_lowercase();
                    let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                        assert!(read > 0, "the request ended early");
                        continue;
                    };
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                        .unwrap_or(0);
                    if read == 0 || sent.len() >= length {
                        break;
                    }
                }
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\
                         Content-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                String::from_utf8_lossy(&raw).into_owned()
            })
            .collect()
    });
    (base_url, handle)
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn recovery_fixture() -> (&'static str, secp256k1::Keypair, String) {
    let mut bytes = [0x11u8; 72];
    let expires_at = 1_800_000_300i64;
    bytes[..8].copy_from_slice(&expires_at.to_be_bytes());
    let challenge = json!({ "challenge": hex::encode(bytes), "expiresAt": expires_at });
    let keys =
        secp256k1::Keypair::from_seckey_slice(&secp256k1::Secp256k1::new(), &[7; 32]).unwrap();
    ("01ARZ3NDEKTSV4RRFFQ69G5FAV", keys, challenge.to_string())
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn a_rate_limited_recovery_sends_the_same_proof_again() {
    let (id, keys, challenge) = recovery_fixture();
    let limited = || {
        (
            "429 Too Many Requests",
            "Retry-After: 1\r\n",
            "{}".to_string(),
        )
    };
    let (base_url, maker) = answer_in_turn(vec![
        limited(),
        ("200 OK", "", challenge),
        limited(),
        ("200 OK", "", json!({ "swapAuth": "c0ffee" }).to_string()),
    ]);
    let client = BoltzApiClientV2::new(base_url, None).unwrap();
    assert_eq!(client.recover_swap_auth(id, &keys).await.unwrap(), "c0ffee");

    let sent = maker.join().unwrap();
    let body = |i: usize| sent[i].split_once("\r\n\r\n").unwrap().1.to_string();
    assert!(sent[0].contains("/auth/challenge") && sent[1].contains("/auth/challenge"));
    assert!(sent[2].contains("/auth/recover") && sent[3].contains("/auth/recover"));
    assert_eq!(body(2), body(3));
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn a_recovery_does_not_wait_past_its_budget_or_retry_a_refusal() {
    let (id, keys, challenge) = recovery_fixture();
    for (status, headers, code) in [
        ("429 Too Many Requests", "Retry-After: 61\r\n", 429),
        ("401 Unauthorized", "", 401),
    ] {
        let (base_url, maker) = answer_in_turn(vec![
            ("200 OK", "", challenge.clone()),
            (status, headers, "{}".to_string()),
        ]);
        let client = BoltzApiClientV2::new(base_url, None).unwrap();
        let error = client.recover_swap_auth(id, &keys).await.unwrap_err();
        assert!(
            matches!(&error, Error::HTTPStatusNotSuccess(s, _) if s.as_u16() == code),
            "{error:?}"
        );
        assert_eq!(maker.join().unwrap().len(), 2);
    }
}

#[test]
fn a_429_without_a_readable_wait_is_ten_seconds() {
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    let wait = |value: Option<&'static str>| {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(RETRY_AFTER, HeaderValue::from_static(value));
        }
        recovery_retry_after(&headers).as_secs()
    };
    assert_eq!(wait(None), 10);
    assert_eq!(wait(Some("Wed, 21 Oct 2026 07:28:00 GMT")), 10);
    assert_eq!(wait(Some("4")), 4);
    assert_eq!(wait(Some("0")), 1);
}

/// The credential must survive the trip from `accept_quote` to the wire.
///
/// `swap_auth_travels_in_the_header_the_maker_reads` pins the header helper
/// in isolation, which leaves the threading between them untested: route
/// `accept_quote` back through `post_json`, or drop the argument in a
/// refactor, and the credential silently stops being sent while both other
/// tests stay green. Every accept then comes back `401 invalid_swap_auth`
/// and the swap runs out to its refund path.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn accept_quote_sends_the_credential_to_the_maker() {
    let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";
    let header = SWAP_AUTH_HEADER.to_lowercase();

    let (base_url, maker) = capture_one_request();
    BoltzApiClientV2::new(base_url, None)
        .unwrap()
        .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, Some(auth))
        .await
        .unwrap();
    let request = maker.join().unwrap().to_lowercase();

    assert!(
        request.starts_with("post /v2/swap/chain/01kzzyb138e7c3hzx7q1ybgaqg/quote "),
        "wrong route, got:\n{request}",
    );
    assert!(
        request.contains(&format!("{header}: {auth}")),
        "accept_quote must put the credential on the wire, got:\n{request}",
    );

    // ...and must send no header at all for a maker that issues none, which
    // is a different thing to the maker than an empty one.
    let (base_url, maker) = capture_one_request();
    BoltzApiClientV2::new(base_url, None)
        .unwrap()
        .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, None)
        .await
        .unwrap();
    let request = maker.join().unwrap().to_lowercase();

    assert!(
        !request.contains(&header),
        "no credential means no header, got:\n{request}",
    );
}

/// A redirect that carried the credential elsewhere must be reported.
///
/// `reqwest` drops only `Authorization`, `Cookie` and `Proxy-Authorization`
/// when a redirect crosses origins, so a custom header follows a `302` to
/// whatever host the `Location` names — this test pins that behaviour as
/// much as it pins the reaction to it. Clients from
/// [`BoltzApiClientV2::default_http_client`] follow no redirects and so
/// never get here; a caller-supplied client, or the browser, can. Nothing
/// can call the credential back at that point, so the requirement is that
/// the caller be told rather than handed a parsed response from a host they
/// never addressed.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn a_redirect_that_carried_the_credential_is_reported() {
    let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

    let (elsewhere_url, elsewhere) = capture_one_request();
    let elsewhere_host = elsewhere_url
        .strip_prefix("http://")
        .and_then(|url| url.strip_suffix("/v2"))
        .unwrap()
        .to_string();
    let (base_url, maker) = capture_one_request_answering(
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere_host}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
        )
        .into_bytes(),
    );

    // A caller-supplied client on reqwest's default policy, which follows.
    let follows_redirects = reqwest::Client::builder().build().unwrap();
    let err = BoltzApiClientV2::with_client(base_url, follows_redirects, None)
        .unwrap()
        .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, Some(auth))
        .await
        .unwrap_err();

    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains(SWAP_AUTH_HEADER)),
        "expected the disclosure to be named, got {err:?}",
    );

    maker.join().unwrap();
    let forwarded = elsewhere.join().unwrap().to_lowercase();
    assert!(
        forwarded.contains(&format!("{}: {auth}", SWAP_AUTH_HEADER.to_lowercase())),
        "reqwest forwards the credential across the hop \u{2014} that is what the \
             error is reporting, and what default_http_client exists to prevent. \
             Got:\n{forwarded}",
    );
}

/// The browser request for a maker call refuses redirects *at the
/// browser*, which is the only thing standing between [`SWAP_AUTH_HEADER`]
/// and whatever host a `302` names: `fetch` strips `Authorization` across
/// an origin hop, never a custom header. Everything reqwest assembled —
/// method, URL, the credential, the JSON content type and the body — must
/// still be on the request, or the policy would have been bought with a
/// broken client.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen_test::wasm_bindgen_test]
fn browser_requests_refuse_redirects_and_keep_the_credential() {
    let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";
    let client = BoltzApiClientV2::new(
        "https://maker.example/v2".to_string(),
        Some(Duration::from_secs(5)),
    )
    .unwrap();
    let url = format!("{}/swap/reverse/quote", client.base_url);
    let req_builder = client
        .http_client
        .post(&url)
        .json(&serde_json::json!({ "quote": true }));
    let req_builder = req_builder.timeout(client.timeout);
    let req_builder = BoltzApiClientV2::maybe_add_swap_auth(req_builder, Some(auth)).unwrap();
    let request = req_builder.build().unwrap();

    let (js_request, _abort) = browser_fetch_request(&request).unwrap();

    assert_eq!(js_request.redirect(), web_sys::RequestRedirect::Error);
    assert_eq!(js_request.method(), "POST");
    assert_eq!(js_request.url(), url);
    let headers = js_request.headers();
    assert_eq!(
        headers.get(SWAP_AUTH_HEADER).unwrap().as_deref(),
        Some(auth)
    );
    assert_eq!(
        headers.get("content-type").unwrap().as_deref(),
        Some("application/json")
    );
    assert!(!js_request.signal().aborted());
}

/// A keyed client sends its key on the rate-card read, not only on the
/// create: the keyed card carries the partner fee in `percentage` and its
/// own `pairHash`, so amounts priced from an anonymous card would not
/// match the keyed create. It also keeps what the maker answered in
/// `X-Kaleido-Attribution`, and reads the partner fee line off the card.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn a_keyed_client_sends_its_key_on_pair_reads_and_keeps_the_answer() {
    let card = br#"{"BTC":{"BTC":{"hash":"keyed","rate":1,"limits":{"minimal":1000,"maximal":100000,"maximalZeroConf":0},"fees":{"percentage":0.6,"partnerPercentage":0.1,"minerFees":150}}}}"#;
    let mut answer = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             X-Kaleido-Attribution: api_key\r\nContent-Length: {}\r\n\r\n",
        card.len()
    )
    .into_bytes();
    answer.extend_from_slice(card);
    let (base_url, maker) = capture_one_request_answering(answer);
    let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t";
    let client =
        crate::partner::KaleidoMakerClient::new(crate::partner::KaleidoMakerClientOptions {
            maker_url: base_url,
            api_key: key.parse().unwrap(),
            timeout: None,
        })
        .unwrap();
    assert_eq!(client.last_attribution(), None);

    let pairs = client.get_submarine_pairs().await.unwrap();
    let request = maker.join().unwrap().to_ascii_lowercase();
    assert!(request.starts_with("get /v2/swap/submarine "), "{request}");
    assert!(
        request.contains(&format!(
            "authorization: bearer {}",
            key.to_ascii_lowercase()
        )),
        "{request}",
    );
    assert_eq!(client.last_attribution(), Some(MakerAttribution::ApiKey));

    let fees = &pairs.get("BTC", "BTC").unwrap().fees;
    assert_eq!(fees.partner_percentage, Some(0.1));
    // 0.6 % of 50 000 is the whole service fee; 0.1 % of it is the partner's.
    assert_eq!(fees.boltz(50_000), 300);
    assert_eq!(fees.partner(50_000), 50);
}

/// A key the maker does not recognise is not an error: the maker answers
/// with the public price and `X-Kaleido-Attribution: none`, the create
/// succeeds, and the client keeps the answer for the app to read.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn an_unrecognised_key_is_reported_as_data_not_an_error() {
    let (base_url, maker) = capture_one_request_answering(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
              X-Kaleido-Attribution: none\r\nContent-Length: 2\r\n\r\n{}"
            .to_vec(),
    );
    let client = BoltzApiClientV2::new(base_url, None).unwrap().with_api_key(
        "kld_live_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
            .parse::<crate::partner::ApiKey>()
            .unwrap(),
    );
    client
        .post_response("swap/reverse", serde_json::json!({}), None)
        .await
        .unwrap();
    maker.join().unwrap();
    assert_eq!(
        client.last_attribution(),
        Some(MakerAttribution::Unattributed)
    );
    // A clone is the same client, and sees the same answer.
    assert_eq!(
        client.clone().last_attribution(),
        Some(MakerAttribution::Unattributed)
    );
}

/// The maker's partner-key refusals reach the caller as data it can act
/// on: the status and the maker's error code, and in the high-level layer
/// `MakerRejected` rather than an unreachable maker. `pair_hash_mismatch`
/// is a keyed create carrying an anonymous card's hash,
/// `extra_fees_unsupported` a per-request fee the maker does not take,
/// `partner_auth_invalid` a malformed `Authorization`.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn partner_key_refusals_surface_as_typed_maker_rejections() {
    use crate::kaleidoswap::{SwapError, SwapErrorCode};

    for (status, code) in [
        ("400 Bad Request", "pair_hash_mismatch"),
        ("400 Bad Request", "extra_fees_unsupported"),
        ("401 Unauthorized", "partner_auth_invalid"),
    ] {
        let body = format!(r#"{{"error":"{code}","details":"refused"}}"#);
        let (base_url, maker) = capture_one_request_answering(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        );
        let client = BoltzApiClientV2::new(base_url, None).unwrap().with_api_key(
            "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                .parse::<crate::partner::ApiKey>()
                .unwrap(),
        );
        let error = client
            .post_json::<Value>("swap/reverse", serde_json::json!({}))
            .await
            .unwrap_err();
        maker.join().unwrap();
        match &error {
            Error::HTTPStatusNotSuccess(got, value) => {
                assert_eq!(got.as_str(), &status[..3], "{code}");
                assert_eq!(value["error"], code, "{code}");
            }
            other => panic!("{code}: expected HTTPStatusNotSuccess, got {other:?}"),
        }
        let swap_error = SwapError::from_core(error, None);
        assert_eq!(swap_error.code, SwapErrorCode::MakerRejected, "{code}");
        assert!(swap_error.message.contains(code), "{}", swap_error.message);
        // A refused create sets no attribution: there was no answer to keep.
        assert_eq!(client.last_attribution(), None, "{code}");
    }
}

/// The partner line is the floor the maker charges, never more than the
/// service fee it is part of, and nothing without a partner percentage.
#[test]
fn the_partner_fee_part_floors_and_stays_inside_the_total() {
    assert_eq!(partner_fee_part(300, 50_000, Some(0.1)), 50);
    // floor(12 345 × 0.1 %) = 12.
    assert_eq!(partner_fee_part(75, 12_345, Some(0.1)), 12);
    assert_eq!(partner_fee_part(10, 50_000, Some(0.1)), 10);
    for absent in [None, Some(0.0), Some(-1.0), Some(f64::NAN)] {
        assert_eq!(partner_fee_part(300, 50_000, absent), 0, "{absent:?}");
    }
    // An anonymous card has no `partnerPercentage`, and serializes back
    // without one.
    let fees: SubmarineFees =
        serde_json::from_str(r#"{"percentage":0.5,"minerFees":150}"#).unwrap();
    assert_eq!(fees.partner_percentage, None);
    assert_eq!(fees.hop_partner_percentage, None);
    assert_eq!(fees.partner(50_000), 0);
    assert_eq!(
        serde_json::to_value(&fees).unwrap(),
        serde_json::json!({"percentage": 0.5, "minerFees": 150})
    );
    // The rate of a swap that pays another swap survives the round trip,
    // zero included.
    let card = serde_json::json!({
        "percentage": 0.6,
        "minerFees": 150,
        "partnerPercentage": 0.1,
        "hopPartnerPercentage": 0.0,
    });
    let fees: SubmarineFees = serde_json::from_value(card.clone()).unwrap();
    assert_eq!(fees.hop_partner_percentage, Some(0.0));
    assert_eq!(serde_json::to_value(&fees).unwrap(), card);
}

#[test]
fn a_maker_attribution_reads_every_value() {
    for (wire, parsed) in [
        ("none", MakerAttribution::Unattributed),
        ("api_key", MakerAttribution::ApiKey),
        ("future", MakerAttribution::Other("future".into())),
    ] {
        assert_eq!(MakerAttribution::parse(wire), parsed);
        assert_eq!(parsed.as_str(), wire);
    }
}

/// A client built for a partner organization must put the key in
/// `Authorization: Bearer …`, and one built without must send no such header
/// at all.
///
/// The header name is pinned to the literal the maker reads rather than to
/// the constant the code writes with — reading it back out of
/// [`API_KEY_HEADER`] would pass under any rename, and a renamed header is a
/// swap the maker records as anonymous while the partner waits for it to
/// appear in their statistics.
#[test]
fn the_organization_key_travels_in_the_authorization_header() {
    assert_eq!(API_KEY_HEADER, "Authorization");

    let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t-Ab_Cd0123456789xyz";
    let base_url = "https://maker.signet.kaleidoswap.com/v2";
    let url = format!("{base_url}/swap/submarine");

    let authenticated = BoltzApiClientV2::new(base_url.to_string(), None)
        .unwrap()
        .with_api_key(key.parse::<crate::partner::ApiKey>().unwrap());
    let request = authenticated
        .maybe_add_api_key(authenticated.http_client.post(&url), &url)
        .unwrap()
        .build()
        .unwrap();
    let sent = request.headers().get("Authorization").unwrap();
    assert_eq!(sent.to_str().unwrap(), format!("Bearer {key}"));
    assert!(
        sent.is_sensitive(),
        "the key must be marked sensitive, or HTTP/2 indexes it into the HPACK \
             dynamic table",
    );

    // The generic client authenticates nothing — that is the whole contract
    // with a Boltz maker, which has no notion of an organization key.
    let generic = BoltzApiClientV2::new(base_url.to_string(), None).unwrap();
    let request = generic
        .maybe_add_api_key(generic.http_client.post(&url), &url)
        .unwrap()
        .build()
        .unwrap();
    assert!(request.headers().get("Authorization").is_none());
}

/// The key must never be attached to a request addressed anywhere but the
/// maker it was configured for.
///
/// It is a permanent organization credential. Esplora, the Platform API, a
/// merchant webhook and a second maker would each learn a secret they have
/// no use for, and any of them could then attribute their own swaps to that
/// organization. Nothing in this client builds such a URL today; the check
/// is what keeps that true when something does.
#[test]
fn the_organization_key_is_bound_to_the_configured_origin() {
    let base_url = "https://maker.signet.kaleidoswap.com/v2";
    let client = BoltzApiClientV2::new(base_url.to_string(), None)
        .unwrap()
        .with_api_key(
            "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                .parse::<crate::partner::ApiKey>()
                .unwrap(),
        );

    for elsewhere in [
        "https://blockstream.info/api/tx",
        "https://api.kaleidoswap.com/v1/whatever",
        "https://maker.signet.kaleidoswap.evil/v2/swap/submarine",
        // Same host, different port: a different server.
        "https://maker.signet.kaleidoswap.com:8443/v2/swap/submarine",
        // Same host, plain HTTP: the key would go out in clear.
        "http://maker.signet.kaleidoswap.com/v2/swap/submarine",
    ] {
        let err = client
            .maybe_add_api_key(client.http_client.post(elsewhere), elsewhere)
            .unwrap_err();
        assert!(
            matches!(&err, Error::Protocol(msg) if msg.contains("refusing to send")),
            "the key must not go to {elsewhere}, got {err:?}",
        );
        // ...and the message must not be the thing that leaks it.
        assert!(!format!("{err:?}").contains("s3cr3t"), "{err:?}");
    }

    // Any path under the configured origin is the maker.
    let same = format!("{base_url}/swap/chain/some-id/quote");
    assert!(client
        .maybe_add_api_key(client.http_client.post(&same), &same)
        .is_ok());
}

/// The key must reach the wire on every route, not only on create.
///
/// Attribution is decided when the maker sees the request, and the SDK sends
/// the key by carrying it on the client rather than by threading it through
/// each call — so the test that matters is that a route nobody thought about
/// still carries it.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn an_authenticated_client_sends_the_key_on_every_route() {
    let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t-Ab_Cd0123456789xyz";
    let expected = format!("authorization: bearer {}", key.to_lowercase());

    // A GET route: no request body, nothing swap-specific, still attributed.
    let (base_url, maker) = capture_one_request();
    let client = BoltzApiClientV2::new(base_url, None)
        .unwrap()
        .with_api_key(key.parse::<crate::partner::ApiKey>().unwrap());
    let _ = client.get_height().await;
    let request = maker.join().unwrap().to_lowercase();
    assert!(
        request.starts_with("get /v2/chain/heights "),
        "wrong route, got:\n{request}",
    );
    assert!(
        request.contains(&expected),
        "a GET must carry the organization key, got:\n{request}",
    );

    // A POST route, alongside the per-swap credential: the two are separate
    // headers answering separate questions, and both must go out.
    let (base_url, maker) = capture_one_request();
    let client = BoltzApiClientV2::new(base_url, None)
        .unwrap()
        .with_api_key(key.parse::<crate::partner::ApiKey>().unwrap());
    let swap_auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";
    client
        .accept_quote("01KZZYB138E7C3HZX7Q1YBGAQG", 100_000, Some(swap_auth))
        .await
        .unwrap();
    let request = maker.join().unwrap().to_lowercase();
    assert!(
        request.contains(&expected),
        "a POST must carry the organization key, got:\n{request}",
    );
    assert!(
        request.contains(&format!("{}: {swap_auth}", SWAP_AUTH_HEADER.to_lowercase())),
        "the per-swap credential must still go out beside it, got:\n{request}",
    );

    // And an unauthenticated client sends neither.
    let (base_url, maker) = capture_one_request();
    let _ = BoltzApiClientV2::new(base_url, None)
        .unwrap()
        .get_height()
        .await;
    let request = maker.join().unwrap().to_lowercase();
    assert!(
        !request.contains("authorization:"),
        "the generic client must authenticate nothing, got:\n{request}",
    );
}

/// A response that came back from a host the client never addressed must
/// fail, even though the key itself did not travel there.
///
/// `reqwest` and `fetch` both drop `Authorization` across an origin hop, so
/// the key is not disclosed — but the swap this would otherwise parse came
/// from whoever answered, not from the maker, and the error has to say which
/// of those two things happened so the caller knows whether to revoke
/// anything.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn a_redirect_away_from_the_maker_fails_an_authenticated_request() {
    let key = "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t-Ab_Cd0123456789xyz";

    let (elsewhere_url, elsewhere) = capture_one_request();
    let elsewhere_host = elsewhere_url
        .strip_prefix("http://")
        .and_then(|url| url.strip_suffix("/v2"))
        .unwrap()
        .to_string();
    let (base_url, maker) = capture_one_request_answering(
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere_host}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
        )
        .into_bytes(),
    );

    // A caller-supplied client on reqwest's default policy, which follows.
    let follows_redirects = reqwest::Client::builder().build().unwrap();
    let err = BoltzApiClientV2::with_client(base_url, follows_redirects, None)
        .unwrap()
        .with_api_key(key.parse::<crate::partner::ApiKey>().unwrap())
        .get_height()
        .await
        .unwrap_err();

    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains(API_KEY_HEADER)),
        "expected the hop to be reported, got {err:?}",
    );
    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains("did not travel")),
        "the error must say the key stayed put, or the caller revokes a key \
             that was never exposed: {err:?}",
    );
    // The port is part of naming where it went: both ends are 127.0.0.1
    // here, and "redirected to 127.0.0.1" would read like a bug in the SDK.
    let redirected_to = elsewhere_url.strip_suffix("/v2").unwrap();
    assert!(
        matches!(&err, Error::Protocol(msg) if msg.contains(redirected_to)),
        "the error must name the origin including its port, got {err:?}",
    );

    maker.join().unwrap();
    let forwarded = elsewhere.join().unwrap().to_lowercase();
    assert!(
        !forwarded.contains("authorization:"),
        "reqwest must drop the key across the hop \u{2014} that is what the error \
             reports. Got:\n{forwarded}",
    );
}

/// A client built through `with_client_builder` must not follow a redirect,
/// whatever the caller configured.
///
/// This is the guarantee that makes the after-the-fact check unnecessary on
/// native rather than load-bearing, and it cannot be recovered later: a
/// `reqwest::Client` does not report its redirect policy, and a
/// `reqwest::Response` carries only the URL the chain ended at — so a chain
/// that detoured through another host and came back looks exactly like no
/// redirect at all, while `X-Swap-Auth` rode along to the detour. Taking the
/// builder instead of the built client is what closes that.
///
/// `Location` points at a port nothing listens on, so following it could
/// only fail as a connection error. Coming back as the `302` itself is the
/// proof it was declined.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn a_client_from_a_caller_supplied_builder_declines_redirects() {
    use crate::partner::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions};

    let dead_port = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().port()
    };
    let (base_url, maker) = capture_one_request_answering(
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{dead_port}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
        )
        .into_bytes(),
    );

    // `reqwest::Client::builder()` defaults to following up to 10 redirects.
    // The point is that the caller does not get to keep that here.
    let client = KaleidoMakerClient::with_client_builder(
        KaleidoMakerClientOptions {
            maker_url: base_url,
            api_key: "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
                .parse::<ApiKey>()
                .unwrap(),
            timeout: None,
        },
        reqwest::Client::builder(),
    )
    .expect("a loopback http maker is the regtest harness");

    let err = client.get_height().await.unwrap_err();
    assert!(
        matches!(&err, Error::HTTPStatusNotSuccess(status, _) if status.as_u16() == 302),
        "the 302 must surface as its own status, not be chased: {err:?}",
    );
    assert!(
        !matches!(&err, Error::Protocol(msg) if msg.contains("was redirected to")),
        "the hop must be declined outright, not reported after the fact: {err:?}",
    );

    maker.join().unwrap();
}

/// The same guarantee, on the constructor almost every caller uses.
///
/// `KaleidoMakerClient::new` gets its policy indirectly, from
/// `default_http_client`, which trunk never tested either. Without this,
/// a regression there would silently remove the guarantee for the primary
/// path while the caller-supplied-builder test above kept passing.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn the_default_maker_client_declines_redirects() {
    use crate::partner::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions};

    let dead_port = {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap().port()
    };
    let (base_url, maker) = capture_one_request_answering(
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{dead_port}/v2/elsewhere\r\n\
                 Content-Length: 0\r\n\r\n"
        )
        .into_bytes(),
    );

    let client = KaleidoMakerClient::new(KaleidoMakerClientOptions {
        maker_url: base_url,
        api_key: "kld_test_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t"
            .parse::<ApiKey>()
            .unwrap(),
        timeout: None,
    })
    .expect("a loopback http maker is the regtest harness");

    let err = client.get_height().await.unwrap_err();
    assert!(
        matches!(&err, Error::HTTPStatusNotSuccess(status, _) if status.as_u16() == 302),
        "the 302 must surface as its own status, not be chased: {err:?}",
    );

    maker.join().unwrap();
}

/// A redirect that changes only the scheme must say **revoke the key**.
///
/// This is the one hop where the SDK's notion of an origin and `reqwest`'s
/// disagree, and the disagreement runs the dangerous way. `same_origin` is
/// scheme-sensitive; `redirect::remove_sensitive_headers` compares host and
/// effective port and never looks at the scheme, so `https://h` →
/// `http://h:443` keeps `Authorization` and re-sends a permanent
/// organization credential in cleartext. Choosing the advice from the
/// SDK's own rule would tell the partner there was nothing to revoke at
/// exactly the moment their key hit the wire in the clear.
///
/// Pinned against a constructed pair of URLs rather than a live socket:
/// standing up an HTTPS listener with a trusted certificate for this is a
/// lot of machinery to pin one boolean, and the boolean is the whole bug.
#[test]
fn a_scheme_only_redirect_says_revoke_the_key() {
    let secure: reqwest::Url = "https://maker.signet.kaleidoswap.com/v2".parse().unwrap();

    // Explicit :443 is how reqwest sees it: same host, same effective port,
    // so it keeps the header. The SDK still calls it a different origin.
    let downgraded: reqwest::Url = "http://maker.signet.kaleidoswap.com:443/v2/x"
        .parse()
        .unwrap();
    assert!(
        !same_origin(&secure, &downgraded),
        "a scheme change is a different origin to the SDK",
    );
    assert!(
        !redirect_strips_api_key(&secure, &downgraded),
        "reqwest compares host and port only — if this ever changes, the \
             advice below can be relaxed",
    );
    let advice = api_key_redirect_advice(&secure, &downgraded);
    assert!(advice.contains("revoke it"), "{advice}");
    assert!(
        !advice.contains("did not travel"),
        "the key did travel, in the clear: {advice}",
    );

    // A host change is the ordinary case, and there the *direct* hop really
    // does drop the header — so the partner must not be sent to revoke a
    // live key.
    let elsewhere: reqwest::Url = "https://elsewhere.example.com/v2/x".parse().unwrap();
    assert!(redirect_strips_api_key(&secure, &elsewhere));
    let advice = api_key_redirect_advice(&secure, &elsewhere);
    assert!(advice.contains("did not travel"), "{advice}");
    assert!(!advice.contains("revoke it"), "{advice}");
    // ...but "direct" is all this function can see. `reqwest` applies its
    // rule to each hop against the one before it, while a `Response` carries
    // only the URL the chain ended at, so `https://maker` →
    // `http://maker:443` → `https://elsewhere` lands here having leaked the
    // key in the clear on the first hop. The reassurance has to name the
    // chain it cannot rule out, or that partner is told there is nothing to
    // revoke at exactly the wrong moment.
    assert!(
        advice.contains("chain of redirects"),
        "the advice must not promise more than the final URL can support: \
             {advice}",
    );

    // ...as is a port change on the same host.
    let other_port: reqwest::Url = "https://maker.signet.kaleidoswap.com:8443/v2/x"
        .parse()
        .unwrap();
    assert!(redirect_strips_api_key(&secure, &other_port));
    assert!(api_key_redirect_advice(&secure, &other_port).contains("did not travel"));
}

/// An unauthenticated client must keep following redirects and parsing what
/// comes back.
///
/// The redirect check is new on the GET path, and it guards a credential
/// nobody without a key has. A caller pointed at a maker that answers `302`
/// — a vanity host, a trailing-slash normalisation — worked before this
/// change and has to keep working.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[tokio::test]
async fn a_keyless_client_still_follows_a_redirect_off_its_base_url() {
    let body = r#"{"BTC":800000,"L-BTC":1}"#;
    let (elsewhere_url, elsewhere) = capture_one_request_answering(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\
                 \r\n\r\n{body}",
            body.len(),
        )
        .into_bytes(),
    );
    let elsewhere_host = elsewhere_url
        .strip_prefix("http://")
        .and_then(|url| url.strip_suffix("/v2"))
        .unwrap()
        .to_string();
    let (base_url, maker) = capture_one_request_answering(
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere_host}/v2/chain/heights\r\n\
                 Content-Length: 0\r\n\r\n"
        )
        .into_bytes(),
    );

    let follows_redirects = reqwest::Client::builder().build().unwrap();
    let heights = BoltzApiClientV2::with_client(base_url, follows_redirects, None)
        .unwrap()
        .get_height()
        .await
        .expect("a keyless client carries nothing a redirect could disclose");
    assert_eq!(heights.btc, 800_000);

    maker.join().unwrap();
    elsewhere.join().unwrap();
}

/// `{:?}` on a create response must not print the credential.
///
/// It is the taker's full capability over the swap, and logging a whole
/// response is the ordinary way to trace one — so the derive would put the
/// credential wherever those logs go.
#[test]
fn debug_redacts_the_swap_auth_credential() {
    let auth = "c0ffee2ac2b0d2ff1a8f5b7e6d4c3b2a19081726354453627180a9b8c7d6e5f4";

    let chain: CreateChainResponse =
        serde_json::from_value(chain_create_response_json(Some(auth))).unwrap();
    let rendered = format!("{chain:?}");

    assert!(
        !rendered.contains(auth),
        "the credential must not reach a log line, got:\n{rendered}",
    );
    assert!(
        rendered.contains("swap_auth: Some(<redacted>)"),
        "{rendered}"
    );
    // Everything else still prints, so the redaction did not cost the
    // response its usefulness in a log.
    assert!(
        rendered.contains("01KZZYB138E7C3HZX7Q1YBGAQG"),
        "{rendered}"
    );
    assert!(rendered.contains("claim_details"), "{rendered}");

    let none: CreateChainResponse =
        serde_json::from_value(chain_create_response_json(None)).unwrap();
    assert!(
        format!("{none:?}").contains("swap_auth: None"),
        "whether the maker issued one is still worth seeing",
    );
}

/// `{:?}` on a create or restore DTO must not print a Liquid blinding key.
///
/// It is the private key that unblinds the swap's confidential outputs,
/// so a log line carrying it hands the reader every amount and asset
/// behind them. `LiquidSwapScript` already withholds it from `Debug`; the
/// DTOs it is parsed from printed it verbatim.
#[test]
fn debug_redacts_liquid_blinding_keys() {
    let key = "07e3b7a6c5d4f3a2b1908f7e6d5c4b3a2918f7e6d5c4b3a2918f7e6d5c4b3a29";
    let tree = serde_json::json!({
        "claimLeaf": {"output": "00", "version": 196},
        "refundLeaf": {"output": "01", "version": 196},
    });
    let server_key = "0276177bcce18ee504d87511991653ca9736a32f58066331e8bc93f1a3cf5dd1f2";

    let submarine: CreateSubmarineResponse = serde_json::from_value(serde_json::json!({
        "acceptZeroConf": false,
        "address": "el1qqlockup",
        "bip21": "liquidnetwork:el1qqlockup?amount=0.001",
        "claimPublicKey": server_key,
        "expectedAmount": 100_000,
        "id": "submarine-id",
        "swapTree": tree,
        "timeoutBlockHeight": 200,
        "blindingKey": key,
    }))
    .unwrap();
    let reverse: CreateReverseResponse = serde_json::from_value(serde_json::json!({
        "id": "reverse-id",
        "invoice": null,
        "swapTree": tree,
        "lockupAddress": "el1qqlockup",
        "refundPublicKey": server_key,
        "timeoutBlockHeight": 200,
        "onchainAmount": 100_000,
        "blindingKey": key,
    }))
    .unwrap();
    let mut chain_json = chain_create_response_json(None);
    chain_json["claimDetails"]["blindingKey"] = serde_json::json!(key);
    chain_json["lockupDetails"]["blindingKey"] = serde_json::json!(key);
    let chain: CreateChainResponse = serde_json::from_value(chain_json).unwrap();
    let details = serde_json::json!({
        "type": "utxo",
        "tree": tree,
        "amount": 100_000,
        "keyIndex": 7,
        "lockupAddress": "el1qqlockup",
        "serverPublicKey": server_key,
        "timeoutBlockHeight": 144,
        "blindingKey": key,
        "preimageHash": "ab".repeat(32),
    });
    let restore: SwapRestoreResponse = serde_json::from_value(serde_json::json!({
        "id": "restore-id",
        "type": "chain",
        "status": "swap.created",
        "createdAt": 1,
        "from": "BTC",
        "to": "L-BTC",
        "invoice": null,
        "claimDetails": details,
        "refundDetails": details,
    }))
    .unwrap();

    for (name, rendered, keep) in [
        ("submarine", format!("{submarine:?}"), "submarine-id"),
        ("reverse", format!("{reverse:?}"), "reverse-id"),
        ("chain", format!("{chain:?}"), "01KZZYB138E7C3HZX7Q1YBGAQG"),
        ("restore", format!("{restore:?}"), "restore-id"),
    ] {
        assert!(
            !rendered.contains(key),
            "{name}: the blinding key must not reach a log line, got:\n{rendered}",
        );
        assert!(
            rendered.contains("blinding_key: Some(<redacted>)"),
            "{name}: {rendered}"
        );
        // Everything else still prints, so the redaction did not cost the
        // DTO its usefulness in a log.
        assert!(rendered.contains(keep), "{name}: {rendered}");
    }
    // Both chain legs and both restore sides go through the redaction.
    assert_eq!(
        format!("{chain:?}")
            .matches("blinding_key: Some(<redacted>)")
            .count(),
        2
    );
    assert_eq!(
        format!("{restore:?}")
            .matches("blinding_key: Some(<redacted>)")
            .count(),
        2
    );

    // A swap without a blinding key (Bitcoin) still says so.
    let plain: CreateChainResponse =
        serde_json::from_value(chain_create_response_json(None)).unwrap();
    assert!(format!("{plain:?}").contains("blinding_key: None"));
}

/// A 2xx response the SDK cannot deserialize must not put the body in the
/// error. Every create response carries `swapAuth`, the per-swap taker
/// credential, so the body is secret material and this error is routinely
/// logged. The guard does not rest on the struct: the maker sends the field
/// whether or not the SDK models it, and the value redacted below is the
/// one serde chose to echo, not the one the schema happened to name.
#[test]
fn an_unparseable_success_body_is_described_and_not_quoted() {
    // Field order is the maker's, so keep the body a literal: serde reports
    // the first field it cannot take, which here is `timeoutBlockHeight`.
    const UNMODELLED: &str = "sa_live_9f2c0b7d41e84a6f";
    const OFFENDING: &str = "sa_live_0f7ac2b19e6482d5";
    let body = format!(
        r#"{{"id":"01KZZYB138E7C3HZX7Q1YBGAQG",
                 "swapAuth":"{UNMODELLED}",
                 "timeoutBlockHeight":"{OFFENDING}"}}"#
    );

    let err = BoltzApiClientV2::json_from_body::<CreateReverseResponse>(
        reqwest::StatusCode::CREATED,
        body,
    )
    .expect_err("a u32 field given a string cannot deserialize");

    assert_eq!(err.name(), "HTTPResponseBodyInvalid");
    let message = err.message();

    // serde echoes only the value it choked on, so the credential in the
    // sibling field never reaches the message; the one it did choke on is
    // exactly what would have gone out verbatim.
    assert!(!message.contains(UNMODELLED), "leaked the body: {message}");
    assert!(
        !message.contains(OFFENDING),
        "leaked the offending value: {message}"
    );
    assert!(message.contains("<redacted>"), "{message}");

    // What is left is the diagnosis: the mismatch, and the field names the
    // maker sent — including the one the SDK does not model.
    assert!(message.contains("invalid type"), "{message}");
    assert!(message.contains("u32"), "{message}");
    assert!(
        message.contains("body keys: id, swapAuth, timeoutBlockHeight"),
        "{message}"
    );
}

/// The status decides which failure this is. A maker rejection keeps its
/// body, because `invalid_swap_auth` or `pair_hash_mismatch` is the whole
/// diagnosis and callers read it; a 2xx the SDK cannot parse is schema skew
/// and reports as such, naming the field serde missed.
#[test]
fn a_maker_rejection_and_a_schema_mismatch_are_different_errors() {
    let rejected = BoltzApiClientV2::json_from_body::<CreateReverseResponse>(
        reqwest::StatusCode::UNAUTHORIZED,
        r#"{"error":"invalid_swap_auth"}"#.to_owned(),
    )
    .expect_err("401 is not a success status");

    assert_eq!(rejected.name(), "HTTPStatusNotSuccess");
    assert!(
        rejected.message().contains("invalid_swap_auth"),
        "{}",
        rejected.message()
    );

    let skewed = BoltzApiClientV2::json_from_body::<CreateReverseResponse>(
        reqwest::StatusCode::CREATED,
        r#"{"id":"01KZZYB138E7C3HZX7Q1YBGAQG"}"#.to_owned(),
    )
    .expect_err("a create response missing every other field cannot deserialize");

    assert_eq!(skewed.name(), "HTTPResponseBodyInvalid");
    assert!(
        skewed.message().contains("missing field"),
        "{}",
        skewed.message()
    );
}

/// serde renders an unknown enum variant in *backticks* — the same way it
/// renders a field or type name out of the schema — so a body value in an
/// enum-typed field is not covered by redacting double-quoted runs alone.
#[test]
fn a_body_value_serde_reports_in_backticks_is_redacted_too() {
    const CREDENTIAL: &str = "sa_live_9f2c0b7d41e84a6f";
    let body = format!(
        r#"{{"id":"01KZZYB138E7C3HZX7Q1YBGAQG","type":"{CREDENTIAL}",
                 "status":"swap.created","createdAt":1,"from":"BTC","to":"BTC"}}"#
    );

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Kind {
        Reverse,
        Submarine,
        Chain,
    }
    #[derive(Debug, Deserialize)]
    struct Entry {
        #[serde(rename = "type")]
        _kind: Kind,
    }

    let err = BoltzApiClientV2::json_from_body::<Entry>(reqwest::StatusCode::OK, body)
        .expect_err("no variant of Kind matches");

    assert_eq!(err.name(), "HTTPResponseBodyInvalid");
    let message = err.message();

    assert!(
        !message.contains(CREDENTIAL),
        "leaked in backticks: {message}"
    );
    assert!(
        message.contains("unknown variant `<redacted>`"),
        "{message}"
    );
    // The variant names in the same message come from the schema, not the
    // body, and are the half of it worth reading.
    assert!(
        message.contains("expected one of `reverse`, `submarine`, `chain`"),
        "{message}"
    );
}

#[test]
fn a_restore_lists_an_entry_of_an_unknown_type() {
    let entry = |kind: &str| {
        serde_json::json!({"id": "a", "type": kind, "status": "swap.created",
                "createdAt": 1, "from": "BTC", "to": "BTC"})
    };
    let restored: Vec<SwapRestoreResponse> =
        serde_json::from_value(serde_json::json!([entry("later"), entry("submarine")])).unwrap();
    assert!(matches!(restored[0].swap_type, SwapRestoreType::Unknown));
    assert!(matches!(restored[1].swap_type, SwapRestoreType::Submarine));
}

#[test]
fn maker_requests_have_a_deadline_by_default() {
    let url = || "http://127.0.0.1:1/v2".to_string();
    let default = BoltzApiClientV2::new(url(), None).unwrap();
    assert_eq!(default.timeout, DEFAULT_MAKER_TIMEOUT);
    let chosen = Duration::from_secs(5);
    let set = BoltzApiClientV2::new(url(), Some(chosen)).unwrap();
    assert_eq!(set.timeout, chosen);
}

/// The two kinds of delimited run, side by side. `{:?}` escapes a quote
/// inside the string it echoes, so the redactor has to skip the escape
/// rather than read it as the run's end; and a backticked run survives only
/// when the body does not claim it as a value.
#[test]
fn redaction_spares_schema_names_and_covers_escaped_quotes() {
    let body = serde_json::json!({"type": "reverse", "nested": ["from-the-body"]});
    let mut scalars = HashSet::new();
    BoltzApiClientV2::collect_scalars(&body, &mut scalars);

    // A name the schema owns is kept; the same run is redacted once the body
    // claims that string — here `reverse`, which is both.
    assert_eq!(
        BoltzApiClientV2::redact_body_values(
            "missing field `swapTree` at line 1 column 35",
            &scalars
        ),
        "missing field `swapTree` at line 1 column 35",
    );
    assert_eq!(
        BoltzApiClientV2::redact_body_values(
            "unknown variant `reverse`, expected one of `submarine`, `chain`",
            &scalars
        ),
        "unknown variant `<redacted>`, expected one of `submarine`, `chain`",
    );
    // Nesting is no escape from the scalar sweep.
    assert_eq!(
        BoltzApiClientV2::redact_body_values("unknown variant `from-the-body`", &scalars),
        "unknown variant `<redacted>`",
    );
    // A quoted run goes regardless, escapes and all.
    assert_eq!(
        BoltzApiClientV2::redact_body_values(
            r#"invalid type: string "before\"after", expected u32 at line 1 column 9"#,
            &scalars
        ),
        r#"invalid type: string "<redacted>", expected u32 at line 1 column 9"#,
    );
}

#[test]
fn maker_urls_share_one_transport_policy() {
    for (base_url, normalized) in [
        ("https://maker.example/v2/", "https://maker.example/v2"),
        ("http://localhost:9001/v2", "http://localhost:9001/v2"),
        ("http://127.0.0.1:9001/v2", "http://127.0.0.1:9001/v2"),
        ("http://[::1]:9001/v2", "http://[::1]:9001/v2"),
    ] {
        let client = BoltzApiClientV2::new(base_url.to_string(), None).unwrap();
        assert_eq!(client.base_url(), normalized);
    }

    for refused in [
        "http://maker.example/v2",
        "http://localhost.example/v2",
        "ftp://maker.example/v2",
        "https://user:password@maker.example/v2",
        "https://@maker.example/v2",
        "https://maker.example/v2?query",
        "https://maker.example/v2#fragment",
    ] {
        assert!(
            BoltzApiClientV2::new(refused.to_string(), None).is_err(),
            "{refused} must be refused"
        );
    }

    assert!(BoltzApiClientV2::with_client(
        "http://maker.example/v2".to_string(),
        reqwest::Client::new(),
        None,
    )
    .is_err());
}

#[test]
fn default_maker_endpoints_match_their_network() {
    assert_eq!(
        BoltzApiClientV2::default(Network::Signet).unwrap().base_url,
        KALEIDOSWAP_SIGNET_URL_V2,
    );
    assert_eq!(
        BoltzApiClientV2::default(Network::Regtest)
            .unwrap()
            .base_url,
        BOLTZ_REGTEST,
    );
    // No mainnet maker is live, and we run no testnet3 maker at all —
    // signet is our testing network. Neither may fall back to Boltz.
    assert!(BoltzApiClientV2::default(Network::Mainnet).is_err());
    assert!(BoltzApiClientV2::default(Network::Testnet).is_err());
    // The Boltz endpoints stay reachable, but only when named explicitly.
    assert_eq!(
        BoltzApiClientV2::new(BOLTZ_TESTNET_URL_V2.to_string(), None)
            .unwrap()
            .base_url,
        BOLTZ_TESTNET_URL_V2,
    );
}
