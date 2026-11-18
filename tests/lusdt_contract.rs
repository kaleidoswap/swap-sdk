use std::str::FromStr;

use bitcoin::hashes::{ripemd160, sha256, Hash};
use bitcoin::taproot::{
    LeafVersion as BitcoinLeafVersion, TaprootBuilder as BitcoinTaprootBuilder,
};
use bitcoin::{Address as BitcoinAddress, Network as BitcoinNetwork, ScriptBuf};
use elements::{
    opcodes::all::{OP_CHECKSIG, OP_CHECKSIGVERIFY, OP_CLTV, OP_EQUALVERIFY, OP_HASH160, OP_SIZE},
    script::Builder,
    secp256k1_zkp::{PublicKey, Secp256k1, SecretKey},
    taproot::{LeafVersion, TaprootBuilder},
    Address, AddressParams, Script,
};
use lightning_invoice::Bolt11Invoice;
use secp256k1_musig::musig;
use serde_json::Value;

use kaleidoswap::network::{BitcoinChain, Chain, Currency, LiquidChain};
use kaleidoswap::swaps::boltz::{
    CreateChainResponse, CreateReverseResponse, CreateSubmarineResponse, GetChainPairsResponse,
    GetReversePairsResponse, GetSubmarinePairsResponse, Side,
};
use kaleidoswap::util::secrets::Preimage;
use kaleidoswap::{BtcSwapScript, LiquidAssetContext, LiquidSwapScript};

const GOLDEN: &str = include_str!("fixtures/lusdt-v1/liquid-golden-vectors.json");
const WIRE: &str = include_str!("fixtures/lusdt-v1/wire-contract.json");
const LIQUID_CHAIN: &str = include_str!("fixtures/lusdt-v1/liquid-chain-responses.json");

fn value_at<'a>(value: &'a Value, pointer: &str) -> &'a Value {
    value
        .pointer(pointer)
        .unwrap_or_else(|| panic!("fixture path is required: {pointer}"))
}

fn string_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value_at(value, pointer)
        .as_str()
        .unwrap_or_else(|| panic!("fixture path must be a string: {pointer}"))
}

fn assert_asset_id(value: &Value, pointer: &str, expected: &str) {
    let asset = string_at(value, pointer);
    assert_eq!(asset, expected, "wrong asset at {pointer}");
    assert_eq!(hex::decode(asset).expect("asset id must be hex").len(), 32);
}

fn assert_exactly_one_amount(request: &Value) {
    let user = request.get("userLockAmount").is_some();
    let server = request.get("serverLockAmount").is_some();
    assert_ne!(
        user, server,
        "chain requests require exactly one lock amount"
    );
}

#[test]
fn wire_fixture_freezes_the_lusdt_v1_contract() {
    let fixture: Value = serde_json::from_str(WIRE).expect("valid wire fixture");
    assert_eq!(value_at(&fixture, "/schemaVersion"), 1);

    let lusdt = string_at(&fixture, "/assets/lusdt");
    let policy = string_at(&fixture, "/assets/policy");
    assert_ne!(lusdt, policy, "L-USDT is not the Elements policy asset");

    assert_eq!(
        string_at(&fixture, "/amountSemantics/limits"),
        "inputAssetBaseUnits"
    );
    assert_eq!(
        string_at(&fixture, "/amountSemantics/rate"),
        "outputAssetBaseUnitsPerInputAssetBaseUnit"
    );
    assert_eq!(
        string_at(&fixture, "/amountSemantics/quotedFees"),
        "outputAssetBaseUnits"
    );
    assert_eq!(
        string_at(&fixture, "/amountSemantics/elementsFeeOutput"),
        "feeAssetId"
    );

    assert_asset_id(
        &fixture,
        "/pairResponses/submarine/L-USDT/BTC/fromAssetId",
        lusdt,
    );
    assert_asset_id(
        &fixture,
        "/pairResponses/submarine/L-USDT/BTC/feeAssetId",
        policy,
    );
    assert!(value_at(
        &fixture,
        "/pairResponses/submarine/L-USDT/BTC/fees/minerFees"
    )
    .is_number());

    assert_asset_id(
        &fixture,
        "/pairResponses/reverse/BTC/L-USDT/toAssetId",
        lusdt,
    );
    assert_asset_id(
        &fixture,
        "/pairResponses/reverse/BTC/L-USDT/feeAssetId",
        policy,
    );
    assert!(value_at(
        &fixture,
        "/pairResponses/reverse/BTC/L-USDT/fees/minerFees/lockup"
    )
    .is_number());
    assert!(value_at(
        &fixture,
        "/pairResponses/reverse/BTC/L-USDT/fees/minerFees/claim"
    )
    .is_number());

    assert_asset_id(&fixture, "/pairResponses/chain/BTC/L-USDT/toAssetId", lusdt);
    assert_asset_id(
        &fixture,
        "/pairResponses/chain/BTC/L-USDT/feeAssetId",
        policy,
    );
    assert!(value_at(
        &fixture,
        "/pairResponses/chain/BTC/L-USDT/fees/minerFees/server"
    )
    .is_number());
    assert!(value_at(
        &fixture,
        "/pairResponses/chain/BTC/L-USDT/fees/minerFees/user/lockup"
    )
    .is_number());
    assert!(value_at(
        &fixture,
        "/pairResponses/chain/BTC/L-USDT/fees/minerFees/user/claim"
    )
    .is_number());

    let submarine_request = value_at(&fixture, "/create/submarine/request");
    assert_eq!(string_at(submarine_request, "/from"), "L-USDT");
    assert_eq!(string_at(submarine_request, "/to"), "BTC");
    assert!(submarine_request.get("fromAmount").is_none());
    let invoice = Bolt11Invoice::from_str(string_at(submarine_request, "/invoice"))
        .expect("fixture BOLT11 invoice must be valid");
    assert_eq!(invoice.amount_milli_satoshis(), Some(100_000_000));
    let invoice_sat = invoice.amount_milli_satoshis().unwrap() / 1_000;
    let service_fee_sat = invoice_sat * 5 / 1_000;
    let miner_fee_sat = value_at(
        &fixture,
        "/pairResponses/submarine/L-USDT/BTC/fees/minerFees",
    )
    .as_u64()
    .unwrap();
    let rate = value_at(&fixture, "/pairResponses/submarine/L-USDT/BTC/rate")
        .as_f64()
        .unwrap();
    let expected_input =
        ((invoice_sat + service_fee_sat + miner_fee_sat) as f64 / rate).ceil() as u64;
    assert_eq!(
        value_at(&fixture, "/create/submarine/response/expectedAmount").as_u64(),
        Some(expected_input)
    );

    for pointer in [
        "/create/chain/userAmountRequest",
        "/create/chain/serverAmountRequest",
    ] {
        let request = value_at(&fixture, pointer);
        assert_exactly_one_amount(request);
        assert!(request.get("userAddress").is_none());
    }

    let submarine_response = value_at(&fixture, "/create/submarine/response");
    assert!(submarine_response.get("blindingKey").is_none());
    assert!(submarine_response
        .get("referralId")
        .is_some_and(Value::is_null));
    assert_asset_id(submarine_response, "/assetId", lusdt);
    assert_asset_id(submarine_response, "/feeAssetId", policy);

    let reverse_response = value_at(&fixture, "/create/reverse/response");
    assert!(reverse_response
        .get("blindingKey")
        .is_some_and(Value::is_null));
    assert_asset_id(reverse_response, "/assetId", lusdt);
    assert_asset_id(reverse_response, "/feeAssetId", policy);

    let bitcoin_lock = value_at(&fixture, "/create/chain/response/lockupDetails");
    assert!(bitcoin_lock.get("assetId").is_none());
    assert!(bitcoin_lock.get("blindingKey").is_none());
    let liquid_lock = value_at(&fixture, "/create/chain/response/claimDetails");
    assert!(liquid_lock.get("blindingKey").is_some_and(Value::is_null));
    assert_asset_id(liquid_lock, "/assetId", lusdt);
    assert_asset_id(liquid_lock, "/feeAssetId", policy);

    for pointer in [
        "/transactionLookups/submarine/id",
        "/transactionLookups/reverse/id",
        "/transactionLookups/chain/userLock/transaction/id",
        "/transactionLookups/chain/serverLock/transaction/id",
    ] {
        assert_eq!(
            hex::decode(string_at(&fixture, pointer))
                .expect("txid hex")
                .len(),
            32
        );
    }
    assert_eq!(
        string_at(&fixture, "/transactionLookups/transactionNotFound/error"),
        "transaction_not_found"
    );

    let statuses = value_at(&fixture, "/websocketStatusSequence")
        .as_array()
        .expect("status sequence array")
        .iter()
        .map(|status| status.as_str().expect("status string"))
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            "swap.created",
            "transaction.mempool",
            "transaction.confirmed",
            "transaction.server.mempool",
            "transaction.server.confirmed",
            "transaction.claimed",
        ]
    );
}

#[test]
fn sdk_parses_lusdt_pair_cards_and_asset_extensions() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();

    let submarine: GetSubmarinePairsResponse = serde_json::from_value(serde_json::json!({
        "BTC": {},
        "L-BTC": {},
        "L-USDT": value_at(&fixture, "/pairResponses/submarine/L-USDT")
    }))
    .unwrap();
    let reverse: GetReversePairsResponse =
        serde_json::from_value(value_at(&fixture, "/pairResponses/reverse").clone()).unwrap();
    let chain: GetChainPairsResponse = serde_json::from_value(serde_json::json!({
        "BTC": value_at(&fixture, "/pairResponses/chain/BTC"),
        "L-BTC": {}
    }))
    .unwrap();

    let submarine_pair = submarine.get_lusdt_to_btc_pair().unwrap();
    assert_eq!(
        submarine_pair.from_asset_id.as_deref(),
        Some(string_at(&fixture, "/assets/lusdt"))
    );
    assert_eq!(
        submarine_pair.fee_asset_id.as_deref(),
        Some(string_at(&fixture, "/assets/policy"))
    );
    assert_eq!(
        reverse
            .get_btc_to_lusdt_pair()
            .unwrap()
            .to_asset_id
            .as_deref(),
        Some(string_at(&fixture, "/assets/lusdt"))
    );
    assert_eq!(
        chain
            .get_btc_to_lusdt_pair()
            .unwrap()
            .fee_asset_id
            .as_deref(),
        Some(string_at(&fixture, "/assets/policy"))
    );

    let expected_swap_asset = elements::AssetId::from_str(string_at(&fixture, "/assets/lusdt"))
        .expect("fixture L-USDT asset id");
    let expected_policy_asset = elements::AssetId::from_str(string_at(&fixture, "/assets/policy"))
        .expect("fixture policy asset id");
    for context in [
        submarine
            .expected_liquid_asset_context(Currency::LUsdt, Currency::Btc)
            .unwrap()
            .unwrap(),
        reverse
            .expected_liquid_asset_context(Currency::Btc, Currency::LUsdt)
            .unwrap()
            .unwrap(),
        chain
            .expected_liquid_asset_context(Currency::Btc, Currency::LUsdt)
            .unwrap()
            .unwrap(),
    ] {
        assert_eq!(context.swap_asset, expected_swap_asset);
        assert_eq!(context.policy_asset, expected_policy_asset);
    }
}

#[test]
fn lusdt_pin_is_the_trust_anchor_and_the_pair_card_only_a_cross_check() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();
    let reverse: GetReversePairsResponse =
        serde_json::from_value(value_at(&fixture, "/pairResponses/reverse").clone()).unwrap();
    let card = reverse
        .expected_liquid_asset_context(Currency::Btc, Currency::LUsdt)
        .unwrap();
    let pin = string_at(&fixture, "/assets/lusdt");

    // Regtest issues L-USDT per deployment, so the card alone is not enough.
    assert!(LiquidAssetContext::trusted_lusdt(LiquidChain::LiquidRegtest, None).is_err());
    let trusted = LiquidAssetContext::trusted_lusdt(LiquidChain::LiquidRegtest, Some(pin))
        .unwrap()
        .cross_check_pair_card(card)
        .unwrap();
    assert_eq!(Some(trusted), card);

    // A maker that advertises another asset as L-USDT is refused before any
    // swap is created, however self-consistent its card and response are.
    let mut substituted = reverse.clone();
    substituted
        .pairs
        .get_mut("BTC")
        .unwrap()
        .get_mut("L-USDT")
        .unwrap()
        .to_asset_id =
        Some("2222222222222222222222222222222222222222222222222222222222222222".to_string());
    let substituted_card = substituted
        .expected_liquid_asset_context(Currency::Btc, Currency::LUsdt)
        .unwrap();
    let err = trusted.cross_check_pair_card(substituted_card).unwrap_err();
    assert!(err.to_string().contains("pair card"), "{err}");

    // The frozen response validates against the trusted context.
    let response: CreateReverseResponse =
        serde_json::from_value(value_at(&fixture, "/create/reverse/response").clone()).unwrap();
    let claim_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/reverse/request/claimPublicKey",
    ))
    .unwrap();
    let preimage =
        Preimage::from_sha256_str(string_at(&fixture, "/create/reverse/request/preimageHash"))
            .unwrap();
    response
        .validate_with_currency_and_asset_context(
            &preimage,
            &claim_key,
            Chain::Liquid(LiquidChain::LiquidRegtest),
            Some(Currency::LUsdt),
            Some(trusted),
        )
        .unwrap();
}

#[test]
fn pair_responses_accept_omitted_empty_currency_buckets() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();

    let submarine: GetSubmarinePairsResponse = serde_json::from_value(serde_json::json!({
        "L-USDT": value_at(&fixture, "/pairResponses/submarine/L-USDT")
    }))
    .unwrap();
    // The omitted currencies are simply absent — the tolerance the old
    // `default` attributes provided, now inherent in the map — and the one
    // the body does carry parses.
    assert!(!submarine.pairs.contains_key("BTC"));
    assert!(!submarine.pairs.contains_key("L-BTC"));
    assert!(submarine.get_lusdt_to_btc_pair().is_some());

    let reverse: GetReversePairsResponse = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(reverse.pairs.is_empty());

    let chain: GetChainPairsResponse = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(chain.pairs.is_empty());
}

#[test]
fn sdk_constructs_explicit_lusdt_scripts_from_frozen_responses() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();
    let submarine_pairs: GetSubmarinePairsResponse =
        serde_json::from_value(value_at(&fixture, "/pairResponses/submarine").clone()).unwrap();
    let expected_assets = submarine_pairs
        .expected_liquid_asset_context(Currency::LUsdt, Currency::Btc)
        .unwrap();
    let submarine: CreateSubmarineResponse =
        serde_json::from_value(value_at(&fixture, "/create/submarine/response").clone()).unwrap();
    let submarine_refund_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/submarine/request/refundPublicKey",
    ))
    .unwrap();
    let submarine_script =
        LiquidSwapScript::submarine_from_swap_resp(&submarine, submarine_refund_key).unwrap();
    assert!(submarine
        .validate_with_currency(
            string_at(&fixture, "/create/submarine/request/invoice"),
            &submarine_refund_key,
            Chain::Liquid(LiquidChain::LiquidRegtest),
            Some(Currency::LUsdt),
        )
        .is_err());
    submarine
        .validate_with_currency_and_asset_context(
            string_at(&fixture, "/create/submarine/request/invoice"),
            &submarine_refund_key,
            Chain::Liquid(LiquidChain::LiquidRegtest),
            Some(Currency::LUsdt),
            expected_assets,
        )
        .unwrap();
    submarine_script
        .validate_address(LiquidChain::LiquidRegtest, submarine.address.clone())
        .unwrap();
    assert!(submarine_script.blinding_key.is_none());
    assert!(submarine_script.requires_caller_funded_pset());
    assert_eq!(submarine_script.expected_amount, submarine.expected_amount);

    let mut missing_assets = submarine.clone();
    missing_assets.asset_id = None;
    missing_assets.fee_asset_id = None;
    assert!(missing_assets
        .validate_with_currency_and_asset_context(
            string_at(&fixture, "/create/submarine/request/invoice"),
            &submarine_refund_key,
            Chain::Liquid(LiquidChain::LiquidRegtest),
            Some(Currency::LUsdt),
            expected_assets,
        )
        .is_err());

    let mut wrong_asset = submarine.clone();
    wrong_asset.asset_id =
        Some("2222222222222222222222222222222222222222222222222222222222222222".to_string());
    assert!(wrong_asset
        .validate_with_currency_and_asset_context(
            string_at(&fixture, "/create/submarine/request/invoice"),
            &submarine_refund_key,
            Chain::Liquid(LiquidChain::LiquidRegtest),
            Some(Currency::LUsdt),
            expected_assets,
        )
        .is_err());

    let reverse: CreateReverseResponse =
        serde_json::from_value(value_at(&fixture, "/create/reverse/response").clone()).unwrap();
    let reverse_claim_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/reverse/request/claimPublicKey",
    ))
    .unwrap();
    let reverse_preimage =
        Preimage::from_sha256_str(string_at(&fixture, "/create/reverse/request/preimageHash"))
            .unwrap();
    reverse
        .validate_with_currency_and_asset_context(
            &reverse_preimage,
            &reverse_claim_key,
            Chain::Liquid(LiquidChain::LiquidRegtest),
            Some(Currency::LUsdt),
            expected_assets,
        )
        .unwrap();
    let reverse_script =
        LiquidSwapScript::reverse_from_swap_resp(&reverse, reverse_claim_key).unwrap();
    reverse_script
        .validate_address(LiquidChain::LiquidRegtest, reverse.lockup_address.clone())
        .unwrap();
    assert!(reverse_script.blinding_key.is_none());

    let chain: CreateChainResponse =
        serde_json::from_value(value_at(&fixture, "/create/chain/response").clone()).unwrap();
    let chain_claim_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/chain/userAmountRequest/claimPublicKey",
    ))
    .unwrap();
    let chain_refund_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/chain/userAmountRequest/refundPublicKey",
    ))
    .unwrap();
    chain
        .validate_with_currency_and_asset_context(
            &chain_claim_key,
            &chain_refund_key,
            Chain::Bitcoin(BitcoinChain::BitcoinRegtest),
            Chain::Liquid(LiquidChain::LiquidRegtest),
            &sha256::Hash::from_str(string_at(
                &fixture,
                "/create/chain/userAmountRequest/preimageHash",
            ))
            .unwrap(),
            Some(Currency::Btc),
            Some(Currency::LUsdt),
            None,
            expected_assets,
        )
        .unwrap();
    let chain_script = LiquidSwapScript::chain_from_swap_resp(
        Side::Claim,
        chain.claim_details.clone(),
        chain_claim_key,
    )
    .unwrap();
    chain_script
        .validate_address(
            LiquidChain::LiquidRegtest,
            chain.claim_details.lockup_address,
        )
        .unwrap();
    assert!(chain_script.requires_caller_funded_pset());
}

#[test]
fn sdk_rejects_noncanonical_liquid_tree_bytes_and_leaf_versions() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();
    let refund_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/submarine/request/refundPublicKey",
    ))
    .unwrap();

    let mut trailing_opcode: CreateSubmarineResponse =
        serde_json::from_value(value_at(&fixture, "/create/submarine/response").clone()).unwrap();
    trailing_opcode.swap_tree.claim_leaf.output.push_str("00");
    assert!(LiquidSwapScript::submarine_from_swap_resp(&trailing_opcode, refund_key).is_err());

    let mut wrong_version: CreateSubmarineResponse =
        serde_json::from_value(value_at(&fixture, "/create/submarine/response").clone()).unwrap();
    wrong_version.swap_tree.refund_leaf.version = 0xc0;
    assert!(LiquidSwapScript::submarine_from_swap_resp(&wrong_version, refund_key).is_err());
}

fn pubkey_from_secret(secret: &str) -> PublicKey {
    let secp = Secp256k1::new();
    let secret = SecretKey::from_str(secret).expect("valid fixture secret key");
    PublicKey::from_secret_key(&secp, &secret)
}

fn scripts(
    case_name: &str,
    hashlock: ripemd160::Hash,
    claim: PublicKey,
    refund: PublicKey,
    timeout: i64,
) -> (Script, Script) {
    let claim_xonly = claim.x_only_public_key().0.serialize();
    let claim_script = match case_name {
        "submarine" => Builder::new()
            .push_opcode(OP_HASH160)
            .push_slice(hashlock.as_byte_array())
            .push_opcode(OP_EQUALVERIFY)
            .push_slice(&claim_xonly)
            .push_opcode(OP_CHECKSIG)
            .into_script(),
        "reverse" => Builder::new()
            .push_opcode(OP_SIZE)
            .push_int(32)
            .push_opcode(OP_EQUALVERIFY)
            .push_opcode(OP_HASH160)
            .push_slice(hashlock.as_byte_array())
            .push_opcode(OP_EQUALVERIFY)
            .push_slice(&claim_xonly)
            .push_opcode(OP_CHECKSIG)
            .into_script(),
        _ => panic!("unknown golden-vector case"),
    };
    let refund_script = Builder::new()
        .push_slice(&refund.x_only_public_key().0.serialize())
        .push_opcode(OP_CHECKSIGVERIFY)
        .push_int(timeout)
        .push_opcode(OP_CLTV)
        .into_script();
    (claim_script, refund_script)
}

fn musig_internal_key(
    first: PublicKey,
    second: PublicKey,
) -> (musig::KeyAggCache, bitcoin::XOnlyPublicKey) {
    let first = secp256k1_musig::PublicKey::from_slice(&first.serialize()).expect("musig pubkey");
    let second = secp256k1_musig::PublicKey::from_slice(&second.serialize()).expect("musig pubkey");
    let cache = musig::KeyAggCache::new(&[&first, &second]);
    let internal =
        bitcoin::XOnlyPublicKey::from_slice(&cache.agg_pk().to_byte_array()).expect("xonly key");
    (cache, internal)
}

#[test]
fn sdk_derives_the_canonical_liquid_taproot_vectors() {
    let fixture: Value = serde_json::from_str(GOLDEN).expect("valid golden fixture");
    assert_eq!(value_at(&fixture, "/schemaVersion"), 1);

    let preimage_hash = hex::decode(string_at(&fixture, "/inputs/preimageHash")).unwrap();
    let hashlock = ripemd160::Hash::hash(&preimage_hash);
    let claim = pubkey_from_secret(string_at(&fixture, "/inputs/claimPrivateKey"));
    let refund = pubkey_from_secret(string_at(&fixture, "/inputs/refundPrivateKey"));
    assert_eq!(
        hex::encode(claim.serialize()),
        string_at(&fixture, "/inputs/claimPublicKey")
    );
    assert_eq!(
        hex::encode(refund.serialize()),
        string_at(&fixture, "/inputs/refundPublicKey")
    );
    let timeout = value_at(&fixture, "/inputs/timeoutBlockHeight")
        .as_i64()
        .unwrap();
    let leaf_version =
        LeafVersion::from_u8(value_at(&fixture, "/inputs/leafVersion").as_u64().unwrap() as u8)
            .expect("valid Liquid leaf version");

    for case_name in ["submarine", "reverse"] {
        let case = value_at(&fixture, &format!("/cases/{case_name}"));
        let (claim_script, refund_script) = scripts(case_name, hashlock, claim, refund, timeout);
        assert_eq!(
            hex::encode(claim_script.as_bytes()),
            string_at(case, "/claimLeaf/output")
        );
        assert_eq!(
            hex::encode(refund_script.as_bytes()),
            string_at(case, "/refundLeaf/output")
        );
        assert_eq!(value_at(case, "/claimLeaf/version").as_u64(), Some(196));
        assert_eq!(value_at(case, "/refundLeaf/version").as_u64(), Some(196));

        let (first, second) = if case_name == "submarine" {
            (claim, refund)
        } else {
            (refund, claim)
        };
        let (cache, internal) = musig_internal_key(first, second);
        assert_eq!(
            hex::encode(cache.agg_pk().to_byte_array()),
            string_at(case, "/internalKey")
        );

        let spend_info = TaprootBuilder::new()
            .add_leaf_with_ver(1, claim_script, leaf_version)
            .unwrap()
            .add_leaf_with_ver(1, refund_script, leaf_version)
            .unwrap()
            .finalize(&Secp256k1::new(), internal)
            .expect("complete two-leaf tree");
        let merkle_root = spend_info.merkle_root().expect("two-leaf merkle root");
        assert_eq!(
            hex::encode(merkle_root.to_byte_array()),
            string_at(case, "/merkleRoot")
        );
        assert_eq!(
            hex::encode(spend_info.output_key().into_inner().serialize()),
            string_at(case, "/outputKey")
        );

        for (network, params) in [
            ("mainnet", &AddressParams::LIQUID),
            ("testnet", &AddressParams::LIQUID_TESTNET),
            ("regtest", &AddressParams::ELEMENTS),
        ] {
            let address =
                Address::p2tr(&Secp256k1::new(), internal, Some(merkle_root), None, params);
            assert_eq!(
                address.to_string(),
                string_at(case, &format!("/addresses/{network}"))
            );
            assert!(
                address.blinding_pubkey.is_none(),
                "L-USDT fixture address must be explicit"
            );
        }
    }

    assert_eq!(
        string_at(&fixture, "/aliases/chainUserLock"),
        "bitcoinChainUserLock"
    );
    assert_eq!(string_at(&fixture, "/aliases/chainServerLock"), "reverse");
}

#[test]
fn golden_and_wire_agree_on_the_canonical_bitcoin_chain_user_lock() {
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    let wire: Value = serde_json::from_str(WIRE).unwrap();
    let case = value_at(&golden, "/cases/bitcoinChainUserLock");

    assert_eq!(string_at(case, "/aggregationOrder"), "claimFirst");
    let claim_version = value_at(case, "/claimLeaf/version").as_u64().unwrap() as u8;
    let refund_version = value_at(case, "/refundLeaf/version").as_u64().unwrap() as u8;
    assert_eq!(claim_version, 0xc0);
    assert_eq!(refund_version, 0xc0);

    let claim = pubkey_from_secret(string_at(&golden, "/inputs/claimPrivateKey"));
    let refund = pubkey_from_secret(string_at(&golden, "/inputs/refundPrivateKey"));
    let (_, internal) = musig_internal_key(claim, refund);
    assert_eq!(
        hex::encode(internal.serialize()),
        string_at(case, "/internalKey")
    );

    let preimage_hash = hex::decode(string_at(&golden, "/inputs/preimageHash")).unwrap();
    let hashlock = ripemd160::Hash::hash(&preimage_hash);
    let timeout = value_at(&golden, "/inputs/timeoutBlockHeight")
        .as_i64()
        .unwrap();
    let (canonical_claim, canonical_refund) = scripts("reverse", hashlock, claim, refund, timeout);
    assert_eq!(
        hex::encode(canonical_claim.as_bytes()),
        string_at(case, "/claimLeaf/output")
    );
    assert_eq!(
        hex::encode(canonical_refund.as_bytes()),
        string_at(case, "/refundLeaf/output")
    );

    let claim_script = ScriptBuf::from_bytes(
        hex::decode(string_at(case, "/claimLeaf/output")).expect("valid claim leaf hex"),
    );
    let refund_script = ScriptBuf::from_bytes(
        hex::decode(string_at(case, "/refundLeaf/output")).expect("valid refund leaf hex"),
    );
    let spend_info = BitcoinTaprootBuilder::new()
        .add_leaf_with_ver(
            1,
            claim_script,
            BitcoinLeafVersion::from_consensus(claim_version).unwrap(),
        )
        .unwrap()
        .add_leaf_with_ver(
            1,
            refund_script,
            BitcoinLeafVersion::from_consensus(refund_version).unwrap(),
        )
        .unwrap()
        .finalize(&bitcoin::secp256k1::Secp256k1::new(), internal)
        .expect("complete Bitcoin two-leaf tree");
    let merkle_root = spend_info.merkle_root().expect("two-leaf merkle root");
    assert_eq!(
        hex::encode(merkle_root.to_byte_array()),
        string_at(case, "/merkleRoot")
    );
    assert_eq!(
        hex::encode(spend_info.output_key().to_x_only_public_key().serialize()),
        string_at(case, "/outputKey")
    );

    for (network, network_name) in [
        (BitcoinNetwork::Bitcoin, "mainnet"),
        (BitcoinNetwork::Testnet, "testnet"),
        (BitcoinNetwork::Regtest, "regtest"),
    ] {
        let address = BitcoinAddress::p2tr_tweaked(spend_info.output_key(), network);
        assert_eq!(
            address.to_string(),
            string_at(case, &format!("/addresses/{network_name}"))
        );
    }

    // Regression guard for the deposit-shape correction. Both frozen-contract
    // fixtures must describe exactly one BTC chain user-lock address; if the
    // wire-contract shape changes again, this fails loudly instead of letting
    // the golden vectors silently drift back to the old submarine shape.
    let golden_address = string_at(case, "/addresses/regtest");
    assert_eq!(
        golden_address,
        string_at(&golden, "/bitcoinChainUserLock/regtestAddress"),
        "legacy v1 address field must remain synchronized with the full case"
    );
    let wire_address = string_at(&wire, "/create/chain/response/lockupDetails/lockupAddress");
    assert_eq!(
        golden_address, wire_address,
        "golden bitcoinChainUserLock must equal the wire-contract chain lockup address"
    );

    // And that shared address must be exactly what the SDK's own production
    // reconstruction derives for the reverse-style (OP_SIZE 32) user lock, so the
    // frozen value can never diverge from real SDK behavior.
    let chain: CreateChainResponse =
        serde_json::from_value(value_at(&wire, "/create/chain/response").clone()).unwrap();
    let refund_key = bitcoin::PublicKey::from_str(string_at(
        &wire,
        "/create/chain/userAmountRequest/refundPublicKey",
    ))
    .unwrap();
    let lockup_script =
        BtcSwapScript::chain_from_swap_resp(Side::Lockup, chain.lockup_details.clone(), refund_key)
            .unwrap();
    lockup_script
        .validate_address(BitcoinChain::BitcoinRegtest, golden_address.to_string())
        .unwrap();
}

/// The `L-BTC -> L-USDT` and `L-USDT -> L-BTC` chain cards, derived from the
/// frozen `BTC -> L-USDT` card: the L-USDT side carries the L-USDT asset id,
/// the L-BTC side the policy asset.
fn liquid_chain_pairs(fixture: &Value) -> GetChainPairsResponse {
    let lusdt = string_at(fixture, "/assets/lusdt");
    let policy = string_at(fixture, "/assets/policy");
    let card = |from_asset: &str, to_asset: &str| {
        let mut card = value_at(fixture, "/pairResponses/chain/BTC/L-USDT").clone();
        card["fromAssetId"] = serde_json::json!(from_asset);
        card["toAssetId"] = serde_json::json!(to_asset);
        card
    };
    serde_json::from_value(serde_json::json!({
        "BTC": value_at(fixture, "/pairResponses/chain/BTC"),
        "L-BTC": { "L-USDT": card(policy, lusdt) },
        "L-USDT": { "L-BTC": card(lusdt, policy) },
    }))
    .unwrap()
}

#[test]
fn liquid_chain_pair_cards_resolve_the_lusdt_side() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();
    let pairs = liquid_chain_pairs(&fixture);
    let pin = string_at(&fixture, "/assets/lusdt");
    let trusted = LiquidAssetContext::trusted_lusdt(LiquidChain::LiquidRegtest, Some(pin)).unwrap();

    assert!(pairs.get_lbtc_to_lusdt_pair().is_some());
    assert!(pairs.get_lusdt_to_lbtc_pair().is_some());
    for (from, to) in [
        (Currency::Btc, Currency::LUsdt),
        (Currency::LBtc, Currency::LUsdt),
        (Currency::LUsdt, Currency::LBtc),
    ] {
        let card = pairs.expected_liquid_asset_context(from, to).unwrap();
        assert_eq!(card, Some(trusted), "{from} -> {to}");
        assert_eq!(trusted.cross_check_pair_card(card).unwrap(), trusted);
    }

    // The card's L-BTC side is never read as the L-USDT asset.
    let mut swapped = pairs.clone();
    let card = swapped
        .pairs
        .get_mut("L-USDT")
        .unwrap()
        .get_mut("L-BTC")
        .unwrap();
    std::mem::swap(&mut card.from_asset_id, &mut card.to_asset_id);
    let err = swapped
        .expected_liquid_asset_context(Currency::LUsdt, Currency::LBtc)
        .unwrap()
        .map(|card| trusted.cross_check_pair_card(Some(card)))
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("pair card"), "{err}");

    // A card that names another asset as L-USDT is refused against the pin.
    let mut substituted = pairs.clone();
    substituted
        .pairs
        .get_mut("L-BTC")
        .unwrap()
        .get_mut("L-USDT")
        .unwrap()
        .to_asset_id =
        Some("2222222222222222222222222222222222222222222222222222222222222222".to_string());
    let card = substituted
        .expected_liquid_asset_context(Currency::LBtc, Currency::LUsdt)
        .unwrap();
    assert!(trusted.cross_check_pair_card(card).is_err());

    // A card without the L-USDT side's asset id is refused.
    let mut no_asset = pairs.clone();
    no_asset
        .pairs
        .get_mut("L-USDT")
        .unwrap()
        .get_mut("L-BTC")
        .unwrap()
        .from_asset_id = None;
    assert!(no_asset
        .expected_liquid_asset_context(Currency::LUsdt, Currency::LBtc)
        .is_err());

    // A route the maker does not publish is refused, not assumed.
    let mut missing = pairs.clone();
    missing.pairs.remove("L-USDT");
    let err = missing
        .expected_liquid_asset_context(Currency::LUsdt, Currency::LBtc)
        .unwrap_err();
    assert!(err.to_string().contains("missing"), "{err}");

    // Other L-USDT chain routes stay unsupported; L-BTC <-> BTC needs no card.
    assert!(pairs
        .expected_liquid_asset_context(Currency::LUsdt, Currency::Btc)
        .is_err());
    assert_eq!(
        pairs
            .expected_liquid_asset_context(Currency::LBtc, Currency::Btc)
            .unwrap(),
        None
    );
}

/// A Liquid-to-Liquid chain create response from the frozen `BTC -> L-USDT`
/// one: the L-USDT leg keeps the frozen tree and asset ids, the L-BTC leg is
/// the same tree as a plain L-BTC lockup with its own address.
fn liquid_chain_response(fixture: &Value, lusdt_is_lockup: bool) -> CreateChainResponse {
    let claim_key = string_at(fixture, "/create/chain/userAmountRequest/claimPublicKey");
    let refund_key = string_at(fixture, "/create/chain/userAmountRequest/refundPublicKey");
    let lusdt_leg = value_at(fixture, "/create/chain/response/claimDetails").clone();
    let mut lbtc_leg = lusdt_leg.clone();
    for field in ["assetId", "feeAssetId", "blindingKey"] {
        lbtc_leg.as_object_mut().unwrap().remove(field);
    }
    let mut response = value_at(fixture, "/create/chain/response").clone();
    // The server claims the leg we lock (it holds the claim key in the
    // tree) and refunds the leg it locks.
    let (mut lockup, mut claim) = if lusdt_is_lockup {
        (lusdt_leg, lbtc_leg)
    } else {
        (lbtc_leg, lusdt_leg)
    };
    lockup["amount"] = value_at(fixture, "/create/chain/response/lockupDetails/amount").clone();
    claim["amount"] = value_at(fixture, "/create/chain/response/claimDetails/amount").clone();
    lockup["serverPublicKey"] = serde_json::json!(claim_key);
    claim["serverPublicKey"] = serde_json::json!(refund_key);
    response["lockupDetails"] = lockup;
    response["claimDetails"] = claim;
    let mut parsed: CreateChainResponse = serde_json::from_value(response).unwrap();
    let refund_key = bitcoin::PublicKey::from_str(refund_key).unwrap();
    let claim_key = bitcoin::PublicKey::from_str(claim_key).unwrap();
    for (side, details, key) in [
        (Side::Lockup, &mut parsed.lockup_details, refund_key),
        (Side::Claim, &mut parsed.claim_details, claim_key),
    ] {
        let mut script =
            LiquidSwapScript::chain_from_swap_resp(side, details.clone(), key).unwrap();
        // Derive the leg's own address instead of checking the copied one.
        script.funding_addrs = None;
        details.lockup_address = script
            .to_address(LiquidChain::LiquidRegtest)
            .unwrap()
            .to_string();
    }
    parsed
}

#[test]
fn liquid_to_liquid_lusdt_chain_responses_validate_per_leg() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();
    let pin = string_at(&fixture, "/assets/lusdt");
    let trusted = LiquidAssetContext::trusted_lusdt(LiquidChain::LiquidRegtest, Some(pin)).unwrap();
    let liquid = Chain::Liquid(LiquidChain::LiquidRegtest);
    let claim_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/chain/userAmountRequest/claimPublicKey",
    ))
    .unwrap();
    let refund_key = bitcoin::PublicKey::from_str(string_at(
        &fixture,
        "/create/chain/userAmountRequest/refundPublicKey",
    ))
    .unwrap();
    let preimage_hash = sha256::Hash::from_str(string_at(
        &fixture,
        "/create/chain/userAmountRequest/preimageHash",
    ))
    .unwrap();
    let validate = |response: &CreateChainResponse, lusdt_is_lockup: bool| {
        let (from, to, from_assets, to_assets) = if lusdt_is_lockup {
            (Currency::LUsdt, Currency::LBtc, Some(trusted), None)
        } else {
            (Currency::LBtc, Currency::LUsdt, None, Some(trusted))
        };
        response.validate_with_currency_and_asset_context(
            &claim_key,
            &refund_key,
            liquid,
            liquid,
            &preimage_hash,
            Some(from),
            Some(to),
            from_assets,
            to_assets,
        )
    };

    // L-BTC -> L-USDT: L-BTC lockup refunded by script path, L-USDT claimed
    // through a caller-funded PSET.
    let response = liquid_chain_response(&fixture, false);
    validate(&response, false).unwrap();
    let lockup =
        LiquidSwapScript::chain_from_swap_resp(Side::Lockup, response.lockup_details, refund_key)
            .unwrap();
    assert!(!lockup.requires_caller_funded_pset());
    let claim =
        LiquidSwapScript::chain_from_swap_resp(Side::Claim, response.claim_details, claim_key)
            .unwrap();
    assert!(claim.requires_caller_funded_pset());

    // L-USDT -> L-BTC: L-USDT lockup refunded through a caller-funded PSET,
    // L-BTC claimed by script path.
    let response = liquid_chain_response(&fixture, true);
    validate(&response, true).unwrap();
    let lockup = LiquidSwapScript::chain_from_swap_resp(
        Side::Lockup,
        response.lockup_details.clone(),
        refund_key,
    )
    .unwrap();
    assert!(lockup.requires_caller_funded_pset());
    let claim = LiquidSwapScript::chain_from_swap_resp(
        Side::Claim,
        response.claim_details.clone(),
        claim_key,
    )
    .unwrap();
    assert!(!claim.requires_caller_funded_pset());

    // Each leg is checked against its own currency: an L-BTC leg that
    // carries the L-USDT asset, or an L-USDT leg with another asset, fails.
    let mut lbtc_as_lusdt = response.clone();
    lbtc_as_lusdt.claim_details.asset_id = Some(pin.to_string());
    lbtc_as_lusdt.claim_details.fee_asset_id =
        Some(string_at(&fixture, "/assets/policy").to_string());
    assert!(validate(&lbtc_as_lusdt, true).is_err());
    let mut substituted = response.clone();
    substituted.lockup_details.asset_id =
        Some("2222222222222222222222222222222222222222222222222222222222222222".to_string());
    assert!(validate(&substituted, true).is_err());
    // Without the trusted context the L-USDT leg is refused.
    assert!(response
        .validate_with_currency_and_asset_context(
            &claim_key,
            &refund_key,
            liquid,
            liquid,
            &preimage_hash,
            Some(Currency::LUsdt),
            Some(Currency::LBtc),
            None,
            None,
        )
        .is_err());
}

/// `bindings/tests/bindings/lusdt.py` serves these from a local maker; they
/// have to stay what [`liquid_chain_response`] derives and validates.
#[test]
fn frozen_liquid_chain_responses_match_the_derivation() {
    let fixture: Value = serde_json::from_str(WIRE).unwrap();
    let frozen: Value = serde_json::from_str(LIQUID_CHAIN).unwrap();
    for (route, lusdt_is_lockup) in [("L-BTC/L-USDT", false), ("L-USDT/L-BTC", true)] {
        let frozen: CreateChainResponse = serde_json::from_value(frozen[route].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(frozen).unwrap(),
            serde_json::to_value(liquid_chain_response(&fixture, lusdt_is_lockup)).unwrap(),
            "{route}"
        );
    }
}
