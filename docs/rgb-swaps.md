# USDT-RGB submarine and reverse swaps

How a client swaps an RGB asset held on Bitcoin L1 against Lightning BTC through
the maker's Boltz-v2 HTLC swaps:

- **Submarine:** `USDT-RGB → BTC Lightning`. The taker locks the asset in the
  swap tree, the maker pays the invoice and claims through the claim leaf, and
  the taker refunds through the refund leaf after the timeout.
- **Reverse:** `BTC Lightning → USDT-RGB`. The maker locks the asset once the
  hold invoice is accepted, the taker claims through the claim leaf (which
  reveals the preimage), and the maker settles the hold.

The on-chain BTC <-> USDT-RGB swap (`rgb::onchain`, `/v2/swap/atomic`) is a different protocol and is not
covered here.

## The SDK/wallet boundary

The SDK does **not** depend on rgb-lib. rgb-lib is heavy, native-only (SQLite,
no wasm) and wallet-stateful. Every RGB state operation stays in the caller's
RGB wallet, and the SDK owns everything about the HTLC:

| Step | Who | What |
|---|---|---|
| Create, validate | SDK | Tree, keys, hashlock, timelock, address, `scriptPubkey`, `recipientId`, amount, contract id, `htlcSat` |
| Submarine: lock | wallet | rgb-lib `send` (donation, no transport endpoint) to the validated `RgbLockInstructions` |
| Submarine: hand over | SDK | `post_submarine_rgb_lock`: the lock consignment, txid and HTLC vout to `POST /v2/swap/submarine/{id}/rgb-lock` |
| Reverse: fetch lock | SDK | `get_reverse_rgb_lock`: the maker's consignment from `GET /v2/swap/reverse/{id}/rgb-lock` |
| Reverse: accept lock | wallet | `accept_htlc_consignment` pinned to `recipientId`, then `save_new_asset` |
| Spend template | SDK | Unsigned PSBT: HTLC input, `OP_RETURN` (vout 0), colored payout (vout 1) |
| Fund (optional) | wallet | Add BTC inputs and change after vout 1, sign nothing yet |
| Color | wallet | `psbt_op_prepare_with_expiry(output_map {1: amount})` |
| Finalize | SDK | Check that coloring touched only the commitment, check the allocations, sign the HTLC leaf |
| Sign rest, broadcast | wallet | `sign_psbt`/`finalize_psbt` for its own inputs, `psbt_op_mark_broadcast`, broadcast, `psbt_op_apply`, `psbt_op_provide_receive_consignment` |

RGB proxy protocol 1.0 (rgb-lib 0.11.2) has no lookup by recipient id, so lock
consignments move over the maker API, authenticated with the swap's
`swapAuth`. A submarine taker may post again to replace a
consignment rgb-lib refused, until the pay deadline.

A spend whose PSBT lacks the 32-byte RGB commitment at output 0 **burns the
asset**. So the SDK makes an uncolored spend of an RGB HTLC unreachable:
`BtcSwapTx::new_claim/new_refund`, `sign_*`, `partial_sign` and
`SwapScript::construct_*` all refuse a script that carries an RGB context.

## Wire contract

No request changes: the taker sends the Boltz request with
`from: "USDT-RGB", to: "BTC"` (submarine) or `from: "BTC", to: "USDT-RGB"`
(reverse). The create responses gain an `rgb` object:

```json
"rgb": {
  "assetId": "rgb:…",            // contract id
  "amount": 1005,                // contract units; == expectedAmount / onchainAmount
  "recipientId": "bcrt:wvout:…", // rgb-lib witness recipient of scriptPubkey
  "blinding": "123…",            // decimal u64 chosen by the maker
  "htlcSat": 1000,               // sats on the HTLC output
  "claimFeeRate": 5,             // reverse only: the claim fee rate htlcSat funds
  "scriptPubkey": "5120…",       // == address / lockupAddress script
  "minConfirmations": 1
}
```

Units follow each asset leg. Pair `limits` use the **input** asset's base
units; `rate` is output units per input unit; `minerFees` use the **output**
asset's base units. Thus submarine limits use RGB contract units and its fees
use BTC sats; reverse limits use BTC sats and its fees use RGB contract units.
`expectedAmount` (RGB submarine), `onchainAmount` (RGB reverse) and `rgb.amount`
use contract units (6 decimals for USDT-RGB). `htlcSat` always uses BTC sats.

The HTLC is the standard Boltz taproot tree (leaf version `0xc0`), with the
same MuSig aggregation order as BTC: submarine is claim-first, reverse is
refund-first. The SDK validates it through the existing `BtcSwapScript`
reconstruction and address check.

### Response validation (`validate_rgb`)

The response is rejected unless all of these hold:

1. The Boltz checks pass: hashlock, CLTV equal to `timeoutBlockHeight`, our
   key in the right leaf, address recomputed. Both wire leaves must exactly
   match the reconstructed scripts and use leaf version `0xc0`.
2. `rgb` is present, and `rgb.assetId` equals the contract id the **caller**
   pins. The pair cards carry no contract id, and in a reverse swap a
   substituted contract pays the taker in a worthless asset.
3. `rgb.scriptPubkey` equals the script of `address` / `lockupAddress`.
4. `rgb.recipientId` is the canonical rgb-lib encoding of that script: a
   network prefix compatible with the swap's chain, then
   `wvout:` + baid64(`05 ‖ output key`) with the embedded checksum. A recipient
   id for another script would send the taker's lock somewhere else. The SDK
   ports the ~40-line encoder, and golden vectors from `rgb-invoicing`
   0.11.1-rc.11 pin it.
5. `rgb.amount == expectedAmount` (submarine) or `onchainAmount`
   (reverse), and is
   positive.
6. `546 ≤ htlcSat ≤ 1000` on submarines by default. These BTC sats are paid
   to the maker on success; `max_fee` only caps a later claim/refund fee. A
   deliberate local override uses `validate_rgb_with_max_htlc_sat`, native
   `rgb_max_htlc_sat`, or the wasm submarine create method's fourth argument.
   Never derive the cap from the response. On a reverse swap, `claimFeeRate` is present and
   `htlcSat` funds a self-funded claim at that rate with ≥ 546 sat left over.
7. `minConfirmations ≥ 1`. The SDK ignores
   `transportEndpoints` if a maker sends it.
8. `blinding` parses as a `u64`.

A BTC (non-RGB) response that carries an `rgb` object is rejected too.

## Spend construction

`PreparedRgbSpend` mirrors `PreparedLiquidSpend`:

```text
SwapScript::prepare_rgb_claim(RgbPsbtParams)   // reverse
SwapScript::prepare_rgb_refund(RgbPsbtParams)  // submarine, after timeoutBlockHeight
PreparedRgbSpend::template() -> RgbPsbtTemplate
PreparedRgbSpend::fund(funded_psbt) -> PreparedRgbSpend    // CallerInputs only
PreparedRgbSpend::finalize_claim(ColoredRgbPsbt, keys, preimage) -> FinalizedRgbSpend
PreparedRgbSpend::finalize_refund(ColoredRgbPsbt, keys)       -> FinalizedRgbSpend
```

There are two funding modes:

- **`HtlcValue { fee_rate }`.** `[HTLC] → [OP_RETURN, payout = htlcSat − fee]`.
  A claim is 195 vB for the 61-byte reverse claim leaf. It is refused
  with the typed `rgb_fee_input_required` when less than 546 sat would be
  left.
- **`CallerInputs`.** `[HTLC, wallet inputs…] → [OP_RETURN, payout = htlcSat,
  wallet change…]`. This is the way to refund
  a submarine lock whose `htlcSat` cannot cover the fee.

The template is version 2, with `nLockTime` 0 for a claim and the CLTV for a
refund. The HTLC input uses sequence `0xFFFFFFFD` and has `witness_utxo` set.

**Invariants checked at `fund`** (on the funded but uncolored tx):

- version and locktime unchanged;
- exactly one HTLC input, at the pinned outpoint, with the pinned prevout and
  sequence;
- no duplicate inputs, and `witness_utxo` on every input;
- outputs 0 and 1 unchanged, with no other `OP_RETURN`;
- `0 < fee ≤ max_fee`.

The funded tx is then frozen. `fund` returns a new immutable spend; its
`template()` returns the funded PSBT, the current HTLC input index and
`requiresFunding = false`. Keep this new spend for coloring and finalization.

**Invariants checked at `finalize`:**

- The colored tx equals the frozen tx, except that output 0's script became
  `OP_RETURN <32 bytes>`.
- The allocations rgb-lib returned are exactly
  `[{assetId, vout: 1, amount}]`.
- The HTLC input is still unsigned.

Then the SDK signs the script path with `Prevouts::All` at the re-derived HTLC
input index. The witness is `[sig, preimage, claim leaf, control block]` for a
claim and `[sig, refund leaf, control block]` for a refund. The SDK sets
`final_script_witness` and returns the PSBT. When every input is final, it also
returns the extracted transaction.

## Status flow (what the client observes)

**Submarine:**
- `swap.created` / `invoice.set`.
- `transaction.mempool` and `transaction.confirmed` arrive together, only after
  the maker has verified the lock at `minConfirmations`. RGB has no 0-conf
  `mempool`.
- `invoice.pending`, then `invoice.paid`, then `transaction.claimed`.
- Failures: `invoice.failedToPay`, `swap.expired`, `transaction.failed`, plus
  `paymentStatus` `underpaid` / `wrong_asset`. These leave only the refund
  path.

**Reverse:**
- `swap.created`, then `transaction.mempool` (lock broadcast), then
  `invoice.settled`.
- There is **no** `transaction.confirmed`. The client counts the lock's
  confirmations against `minConfirmations` itself; rgb-lib's accept enforces
  it.
- The claim must confirm before `timeoutBlockHeight`, when the maker's refund
  becomes valid.
- `claimFeeRate` is a quote, not a confirmation guarantee. Before paying the
  invoice, compare it with a locally chosen minimum from current fee estimates
  and the remaining timeout. Reject an inadequate quote. If fees rise later,
  select a higher local spend rate; use `CallerInputs` when the HTLC cannot fund
  it, and monitor confirmation until settlement. The SDK does not set a static
  network fee floor.
- RGB spends require the actual accepted colored lock transaction. Never use
  address discovery to choose a colored outpoint; unrelated BTC can pay the
  same address. Contract comparison ignores only cosmetic chunk dashes; callers
  must pin an actual contract id from their trusted wallet or asset registry.

## Cooperative submarine refund

Before the timeout, a taker can refund a submarine lock with the maker's
signature, through the HTLC's MuSig2 key path. It is available only when the
create response advertises `rgb.cooperativeRefund`; the SDK refuses to prepare
one otherwise. Claims and reverse refunds use the script path.

The spend goes through the same prepare, fund and color steps as above, with
`nLockTime` 0. Fee inputs must be native P2WPKH or P2TR. The request goes to
`POST /v2/swap/submarine/{id}/refund`, authenticated with the swap's
`X-Swap-Auth` credential:

```json
{
  "protocol": "rgb-coop-refund-v1",
  "psbt": "<base64 colored PSBT>",
  "index": 0,
  "pubNonce": "<66 bytes hex>",
  "sessionId": "<32 bytes lowercase hex>"
}
```

The response carries `sessionId`, `requestHash`, `pubNonce` and
`partialSignature`. The SDK checks them and the final signature before it
returns the transaction. A signing session is single-use and cannot be
serialized: after a restart, start a new session for the same colored
transaction.

If the maker refuses or is offline, refund through the script path after the
timeout. That changes the lock time, so it needs a new wallet operation.
Reconcile the first one with the chain before aborting it, and never recolor a
spend that may already have been broadcast.
