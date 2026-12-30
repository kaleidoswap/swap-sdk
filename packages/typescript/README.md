# `kaleidoswap`

TypeScript and WebAssembly bindings for KaleidoSwap: Boltz-protocol atomic swaps
(submarine, reverse, and chain) between Bitcoin, Lightning, and Liquid.

## Install

```sh
npm install kaleidoswap
```

## Quickstart: `createKaleidoSwap`

Most integrations want the high-level `createKaleidoSwap`: you name what you
pay and what you receive, and the SDK prices the route, creates the swap, and
follows it to the end, claiming or refunding on its own. The store and the
signer are yours; the SDK holds no key material and never funds anything on
your behalf.

```ts
import {
  createKaleidoSwap,
  FileStore,
  isQuote,
  mnemonicSigner,
} from "kaleidoswap";

const kaleido = await createKaleidoSwap({
  network: "signet",
  store: new FileStore(storeDir),
  signer: mnemonicSigner(swapMnemonic, "signet"),
});

// At startup: finish or refund whatever a previous run left in the store,
// and follow what is still in flight.
const report = await kaleido.resume();
await Promise.allSettled(report.resumed.map((swap) => swap.settled()));

// Quote, start, follow.
const answer = await kaleido.quote({
  pay: "lightning:BTC",
  receive: "liquid:BTC",
  amount: { pay: 50_000 },
});
if (!isQuote(answer)) throw new Error(`${answer.reason}: ${answer.message}`);

const swap = await kaleido.start(answer, { destination: liquidAddress });
console.log(`pay ${swap.action.invoice}`);
await swap.settled(); // rejects with a SwapError on refunded or failed
```

The full surface is [below](#high-level-api-createkaleidoswap); runnable
versions are in [`examples/simple/`](examples/README.md). `createKaleidoSwap`
serves Lightning ↔ on-chain BTC and Lightning ↔ L-BTC; the other routes, and
what each binding reaches, are in the
[route table](https://github.com/kaleidoswap/swap-sdk/blob/trunk/README.md#routes). The sections after the high-level API
document the engine.

## Engine usage

`await init()` takes no argument and behaves the same in both runtimes: browsers
resolve the packaged WebAssembly binary relative to the module, and Node reads it
from disk via the `"node"` export condition. Await it once before constructing
any client.

```ts
import { SwapClient, init } from "kaleidoswap";

await init();
const client = SwapClient.forNetwork("signet");
const pairs = await client.submarinePairs();
```

`"signet"` reaches the live KaleidoSwap maker, so the snippet above runs as
written. [`examples/`](examples/README.md) carries that further: runnable
programs for the high-level surface below (`simple/`) and for the engine
(`advanced/`).

```sh
npm install && npm run build   # the examples import this build
cd examples && npm install && node advanced/pairs.ts
```

`"regtest"` resolves to `http://localhost:9001/v2` and needs this
repository's local harness.

## High-level API: `createKaleidoSwap`

For a swap rather than a protocol. `quote` prices a route, `start` creates the
swap and returns what to pay or fund, and the swap handle follows it to the
end, claiming or refunding on its own; `resume` finishes or refunds whatever a
previous run left in the store. The store and the signer are yours: the SDK
holds no key material and never funds anything on your behalf.
[`examples/simple/`](examples/README.md) has a submarine swap, a reverse swap
and a resume.

```ts
import { createKaleidoSwap, FileStore, mnemonicSigner } from "kaleidoswap";

// Once per process: one FileStore and one KaleidoSwap per store directory.
const kaleido = await createKaleidoSwap({
  network: "signet",
  store: new FileStore(storeDir),
  signer: mnemonicSigner(swapMnemonic, "signet"),
});
const report = await kaleido.resume();
```

`createKaleidoSwap` runs `init()` itself. `FileStore` (Node entry only) keeps
one JSON file per swap; give it a directory under your application's data
directory, outside any source tree and out of version control. A relative
path resolves against the working directory. `MemoryStore` keeps nothing past
the process: use it in tests only, never for a swap you fund. In a browser, or
to keep swaps in your own database, pass any object with `get`, `create`,
`put`, `list` and `nextIndex`: the `SwapStore` interface, whose methods may
return a value or a promise. Records are plain JSON-compatible objects;
persist them verbatim. Their `state` carries the maker's `swapAuth` and the material a
refund needs, so treat the store as secret and do not log records or send them
to telemetry. A wallet that keeps its keys elsewhere, such as a hardware device or a remote
signer, implements `SwapSigner` (`publicKey`, `derivePreimage`, `signSchnorr`,
`musigNonce`, `musigPartialSign`) instead of `mnemonicSigner`: the SDK asks for
public keys and signatures, never for a secret key. The MuSig2 secret nonce
stays in the signer, and each one signs once.

**Store rules.**

- A store belongs to exactly one swap mnemonic.
- Use one `FileStore` and one `KaleidoSwap` per store directory per process.
- Never reset, copy or restore a store from an older backup while its swap
  mnemonic is in use.
- If a store is lost, start a new swap mnemonic.
- On a phone, keep the store directory out of device and cloud backups, so
  that a restore never brings back an older copy of it.

A store of your own follows the same rules, and:

- `create` atomically stores a record only when its id is absent and reports
  whether it did so.
- `put` does not resolve until the record is durably stored.
- `nextIndex` persists the advanced counter before it resolves, is atomic
  across callers, and never goes backwards.

**Resume at startup.** `resume()` moves every swap the store still holds one
step (claiming what is claimable, refunding what is refundable) and returns a
`ResumeReport`: `resumed` (the `Swap`s still in flight), `settled`, `refunded`,
`failed`, and `errors`, the swaps it could not move this pass, each with an
`id`, a `code` and a `message`. Those stay in the store for the next
`resume()`. Follow each swap in `resumed` to the end with `settled()` or
`phases()`; `resume()` does not wait for funding or confirmations.

### A swap in one call

`swap(request)` is `quote` then `start` for a caller who does not need to show
the price first. It names both sides as a quote answers, `from` and `to`, with
exactly one of `fromAmount`, `toAmount` or `invoice`. `mnemonic` stands in for
`signer: mnemonicSigner(...)`, and on Node `store` may be a directory.

```ts
import { createKaleidoSwap } from "kaleidoswap";

const kaleido = await createKaleidoSwap({
  network: "signet",
  store: storeDir,
  mnemonic: swapMnemonic,
});

const swap = await kaleido.swap({
  from: "bitcoin:BTC",
  to: "lightning:BTC",
  invoice,
  refundAddress,
});

console.log(swap.deposit); // { kind: "onchain", address, amount, uri }
for await (const status of swap.updates()) console.log(status);
await swap.completed();
```

`swap.deposit` is what to send, told apart by `kind`: `"lightning"` with an
`invoice`, or `"onchain"` with an `address`, an `amount` and, when the maker
gave one that names exactly those, a BIP21 `uri`. `swap.status` and
`updates()` report one of six states (`waiting_for_payment`, `processing`,
`completed`, `refunding`, `refunded`, `failed`); `phase` and `phases()` keep
the full detail. `completed()` is `settled()`. A refusal rejects `swap()` with
a `SwapError`: `PAIR_UNAVAILABLE`, `AMOUNT_OUT_OF_LIMITS` or `MAKER_REJECTED`.
`quote` takes the same `from`/`to` spelling, and `{ pay, receive, amount }`
works as before.

To show the price first, quote and then swap the answer:

```ts
const quote = await kaleido.quote({
  from: "bitcoin:BTC",
  to: "lightning:BTC",
  invoice,
});
const swap = await kaleido.swap(quote, { refundAddress });
```

`swap(quote, options)` is `start`, and takes the answer as `quote` returned
it: a refusal rejects there with the same codes.

### Quote

Both sides are yours to name, each an `Asset` string: `<layer>:<asset>`.
`"bitcoin:BTC"`, `"lightning:BTC"`, `"liquid:BTC"`, `"liquid:USDT"`,
`"arkade:BTC"`, `"spark:BTC"`, and RGB contracts and Spark tokens by id
(`"bitcoin:rgb:…"`, `"lightning:rgb:…"`, `"spark:btkn…"`). The protocol follows
from the two sides and is reported on the quote, never inferred from an
address. The amount says what it fixes, and each route is priced by one kind:

| Route                                           | Protocol          | `amount`                                                           |
| ----------------------------------------------- | ----------------- | ------------------------------------------------------------------ |
| `lightning:BTC` → `bitcoin:BTC` or `liquid:BTC` | reverse (Boltz)   | `{ pay: sats }` (what you pay) or `{ receive: sats }` (what lands) |
| `bitcoin:BTC` or `liquid:BTC` → `lightning:BTC` | submarine (Boltz) | `{ invoice: bolt11 }`: the invoice the maker pays                  |

Sats are a `bigint`, a safe-integer `number`, or a decimal string. The wrong
kind for a route rejects with a `SwapError` (`INVALID_AMOUNT` or
`INVALID_DESTINATION`) before anything is sent.

```ts
import { isQuote } from "kaleidoswap";

const answer = await kaleido.quote({
  pay: "lightning:BTC",
  receive: "liquid:BTC",
  amount: { pay: 50_000 },
});
if (!isQuote(answer)) throw new Error(`${answer.reason}: ${answer.message}`);
console.log(answer.protocol, answer.fromAmount, answer.toAmount, answer.fees);
```

`quote()` resolves to a `Quote` or a `Refusal`, told apart by `kind` or
`isQuote`. A refusal is a value, not an error: the maker will not trade this
pair or this amount. `reason` is one of `"pair_unavailable"`,
`"amount_below_min"`, `"amount_above_max"`, `"no_liquidity"` and
`"maker_paused"`, `limits` carries the bounds when the amount was the problem,
and `message` says why. Routes this layer does not create swaps for yet (chain
swaps, L-USDT, RGB, Arkade, Spark) are a `"pair_unavailable"` refusal whose
message names where they live.

### Start, act, watch

```ts
import { isSwapError } from "kaleidoswap";

const swap = await kaleido.start(answer, { destination: liquidAddress });
console.log(`pay ${swap.action.invoice}`);

try {
  for await (const phase of swap.phases()) console.log(phase);
  if (swap.phase !== "settled")
    throw new Error(`swap ${swap.id} ended ${swap.phase}`);
} catch (error) {
  if (isSwapError(error)) console.error(error.code, error.message);
  else throw error;
}
```

- `start(quote, { destination, refundAddress })` creates the swap and persists
  it before resolving. `destination` is the address the received asset lands
  on, checked against the asset and the network first; leave it out for a swap
  priced by an invoice, which is its own destination. `refundAddress` is
  required when you pay from chain and ignored when you pay over Lightning.
- `swap.action` (a property) is what you do: pay `invoice` for a swap from
  Lightning, or send exactly `fundingAmount` sats to `fundingAddress` for a
  swap from chain. That is the only step that is yours; the claim and the
  refund are the SDK's.
- `swap.phases(signal?)` follows the swap to the end, claiming or refunding as
  the maker and the chain move, and yields every phase change. It ends on any
  terminal phase, so check `swap.phase` afterwards. `swap.settled(signal?)`
  resolves with the `SwapRecord` on `settled` and rejects with a `SwapError`
  on `refunded` or `failed`. Aborting either rejects with `ABORTED`. Aborting
  stops waiting; this process keeps driving the swap until it ends. A swap moves only while something
  follows it (or `resume()` runs), so keep following it until it ends, and
  resume at the next start if the process stops first.
- `swap.id`, `swap.phase`, `swap.record()` and `kaleido.swap(id)` read state
  without waiting.

### Phases

Every protocol moves through one `SwapPhase` machine. The protocol's own status
stays readable as `swap.record().rawStatus`.

```
created ─▶ awaiting_funding ─▶ funded ─▶ locked ─▶ claiming ─▶ settled
                                           │
                                           ├─▶ refundable ─▶ refunding ─▶ refunded
                                           └─▶ failed
```

`settled`, `refunded` and `failed` are terminal (`TERMINAL_PHASES`). A swap
that becomes `refundable` is refunded by the SDK on its own, cooperatively or
after the timeout; `swap.refund()` is there for a caller who wants to decide.

## Lightning addresses and LNURL-pay

```ts
import { init, resolveLightningAddress } from "kaleidoswap";

await init();
const invoice = await resolveLightningAddress("alice@example.com", 25_000n);
// Pass this fixed-amount BOLT11 to the normal submarine-create flow.
```

The resolver also accepts an encoded `lnurl1...` pay request (including uppercase
encoding). `amountSat` is a positive **bigint in whole satoshis**; unsafe types,
zero, negative values and amounts that overflow the millisatoshi conversion are
rejected. It reuses the Rust LNURL resolver, checks the provider's advertised
amount limits, parses the returned BOLT11 and requires its exact amount and LNURL
metadata description hash to match.
Service and transport errors reject the promise. Native/Python exposes
`await resolve_lightning_address(address, amount_sat)` with the same satoshi unit.

Lookup requires HTTPS for clearnet service and callback URLs; HTTP is accepted
only for onion services (native callers must provide Tor connectivity). Redirects,
URL credentials and fragments are rejected. Each request, including body reads,
has a 30-second deadline in native and browser/Node WASM. It creates no swap
and sends no payment or maker credentials. Browser providers must allow CORS. The resolver does not select or pin the invoice
network or check expiry; callers must apply their invoice and provider trust
policy before using the result. Do not
interpret successful lookup as payment settlement.

When the `lnurl` feature is enabled, HTTPS now uses Rustls with WebPKI roots,
matching the SDK transport and avoiding system OpenSSL dependencies in wheels.
An enterprise CA installed only in the OS trust store is not automatically trusted.

## Fee rates and tip heights for claims and refunds

Use an explicitly configured Esplora endpoint for the chain and network the
transaction spends on. The pure TypeScript helpers require no WASM initialization
and are also exported from the main package:

```ts
import {
  esploraFeeEstimates,
  selectEsploraFeeRate,
  esploraTipHeight,
} from "kaleidoswap/chain-data";

const baseUrl = "https://your-bitcoin-esplora.example/api";
const [fees, tipHeight] = await Promise.all([
  esploraFeeEstimates(baseUrl, { timeoutMs: 10_000 }),
  esploraTipHeight(baseUrl, { timeoutMs: 10_000 }),
]);
const feeRateSatVb = selectEsploraFeeRate(fees, 2); // Target: two blocks; sat/vB.
if (feeRateSatVb === undefined)
  throw new Error("No estimate for the requested target");
```

Fee estimates map positive confirmation targets to positive, finite **sat/vB**
rates; fractional Liquid rates are preserved. Missing targets stay `undefined`.
The tip is an integer block height. An Esplora genesis tip of zero is valid;
missing, failed or malformed tip data rejects rather than producing zero.
The fetch helpers make one request per call and do not cache, retry, select
another target, substitute a fixed fee or switch endpoints. The default deadline
is 30 seconds, including reading the response body; `signal` supports cancellation
and `fetch` supports injected transports. HTTP errors report their status via
`EsploraDataError`, separately from malformed successful responses. Network and
cancellation errors propagate. Requests omit cookies and maker credentials and
refuse redirects. A configured URL that redirects (including HTTP→HTTPS)
fails as a network error; configure the final URL directly.

An empty `{}` fee map is valid when the explorer has no estimates yet.
`selectEsploraFeeRate(fees, target)` chooses the largest available target at or
below the requested block count (equally fast or faster). Missing eligible
estimates return `undefined`; it never substitutes a slower target or a default
fee. Fractional Liquid rates remain fractional. Postpone construction or apply
an explicit application policy when no eligible estimate exists.

Select the endpoint alongside the spend's existing Esplora configuration. Bitcoin,
Liquid, testnet and regtest are distinct, and Mutinynet is not vanilla signet.
The endpoint is trusted chain data; these helpers do not identify its network or
prove relay acceptance. If it is unavailable or has no requested target, postpone
construction or apply an explicit application policy using a verified source on
the same network. Do not silently turn a failure into a usable height or fee.

The existing maker-backed methods remain useful for maker pricing and diagnostics:

| Source                   | Bitcoin                                                  | Liquid                                       |
| ------------------------ | -------------------------------------------------------- | -------------------------------------------- |
| `client.feeEstimation()` | Node's two-block estimate, floored to 1 sat/vB when zero | Fixed 0.1 sat/vB policy; not a live estimate |
| `client.height()`        | Node tip                                                 | Provider tip, or **0** when unavailable      |

Treat the maker's Liquid zero as unavailable; it cannot establish refund maturity.
For client-built claims/refunds, use the explicit Esplora policy above rather than
falling back to that placeholder or the maker's fixed fee. Selecting a fee rate
does not prove that a particular transaction will relay. Liquid relay validation
must cover the intended network and transaction types separately.

## Stateless claim/refund reconciliation

The TypeScript helpers `canRefund`, `canClaim`, `refundSubmarineSwap`,
`refundChainSwap`, `claimReverseSwap` and `claimChainSwap` compose the existing
validated `SwapScript` constructors. They return a signed transaction or
`{ kind: "not-yet", reason }`; they keep no state, run no timers and do not
broadcast. Rust/native retain the lower-level constructors.

```ts
import { refundSubmarineSwap } from "kaleidoswap";

const result = await refundSubmarineSwap({
  status, // fresh maker status for this swap
  tipHeight, // trusted tip of the chain being refunded
  createResponse, // original verified response / timeout
  script, // validated submarine script for this same swap
  params: {
    outputAddress,
    swapId,
    keysSecretHex,
    swapAuth,
    network,
    makerBaseUrl,
    bitcoinEsploraUrl,
    feeSatPerVb: 2, // choose explicitly; fractional Liquid rates work
  },
});
if (result.kind === "signed") {
  // Persist { swapId, action, path, hex, txid, chain } BEFORE broadcasting.
  // Store secrets separately. Application storage/scheduling are your own.
  const hex = result.transaction.hex();
  const txid = result.transaction.txid();
  // await saveSpend(...);
  // await result.transaction.broadcast(network, bitcoinEsploraUrl, liquidEsploraUrl);
}
```

Refund `mode: "auto"` attempts authenticated cooperation on failed/expired swaps
before the timeout, and uses the script path once the lockup chain tip reaches
`timeoutBlockHeight`. At maturity, stale `swap.created`, `invoice.pending` and
unknown maker states cannot veto a unilateral refund. States indicating payment,
claiming or a completed claim remain blocked. UTXO availability and consensus
still decide whether a refund can be mined. `mode: "cooperative"` always requires
the maker, and **refund** refusals propagate without a fallback. Local eligibility
cannot authorize a maker signature or bypass its financial rules (#674).

Claims require independently verified receiving-side chain evidence:
`lockup: { chain: "bitcoin" | "liquid", hex, txid, confirmations }`. Obtain raw
bytes, transaction ID and confirmation count from the application's trusted
chain backend, verify the swap output, and refresh the evidence before signing.
The maker's status is not confirmation proof. Missing evidence or fewer than
`minConfirmations` (default 1) yields `not-yet` before any preimage disclosure.
The WASM constructor verifies the raw transaction's txid and pins input selection
to that transaction; it neither discovers a different mempool HTLC nor
rebroadcasts the lockup. `allowZeroConf: true` explicitly accepts an unconfirmed
lockup, but still requires its raw bytes and txid.

The same policy is enforced inside the WASM core, for every caller of
`constructClaim`, `constructCooperativeClaim` and `prepareLiquidClaim` and not
only for the helpers: before the preimage is sent to the maker or placed in a
witness, the core asks the Esplora the params name for the tip height and the
lockup output's status, and refuses a lockup the source has not seen, one with
fewer than `minConfirmations` confirmations (unless `allowZeroConf`), one with a
spend already visible in the mempool or in a block, and a tip within
`claimSafetyMarginBlocks` of the swap timeout. The `TxParams` fields
`minConfirmations`, `allowZeroConf`, `claimSafetyMarginBlocks` and
`allowConflictingSpend` configure it; the helpers forward their own options.
`allowConflictingSpend` exists for one case only, fee-bumping a stuck claim of
your own, and never admits a spend that is already in a block.

Before paying a reverse swap's invoice or funding a chain swap, check the
response's timeouts against a trusted tip: `validateReverseTimeoutHeadroom(
response, tipHeight, minHeadroomBlocks)` and `validateChainTimeoutHeadroom(
response, network, fromChain, fromHeight, toChain, toHeight,
minClaimHeadroomBlocks)`. The maker refunds the legs you claim at their
timeouts, so a response whose timeout is mature or nearly so is one where your
claim would reveal the preimage for a payout the maker can take back. Use
`esploraTipHeight` for the heights; the maker's `height()` is the maker's claim,
not the chain's.

Claims stop before the deadline by `claimSafetyMarginBlocks`: default 6 blocks
for Bitcoin and 60 for Liquid. Override this policy explicitly; 0 accepts an
expiry race. These margins cannot guarantee confirmation in time. Chain swaps
use **lockup** tip/timeouts for refunds and **claim** tip/timeouts for claims.
Pass the full response with `lockupDetails`/`claimDetails` or the appropriate
side's details. Snapshots can be stale or reorged; construction/broadcast errors
still propagate, and a signed result must be saved and broadcast promptly.

Reverse claims in `mode: "auto"` prefer cooperation. Chain claims prefer it when
both `lockupScript` and the distinct `refundKeysSecretHex` are provided. If a
cooperative claim fails, auto mode immediately builds the unilateral script
claim against the same pinned lockup: the maker may already know the preimage.
Explicit `mode: "cooperative"` propagates failures, and callers must urgently
switch to `mode: "script"` after a refusal. If both paths fail, the coded
`ClaimFallbackFailed` error carries both causes and requires urgent script-path
recovery. There is no automatic broadcast or network retry.

Every construction needs exactly one positive `feeSatPerVb` or integer
`feeAbsoluteSat`. Optional `feeLimits: { maxFeeSatPerVb, maxFeeAbsoluteSat }`
rejects an excessive configured fee before signing. No maker fee default is
assumed. The explicit Esplora helpers from [PR #112](https://github.com/kaleidoswap/swap-sdk/pull/112)
provide fee estimates and tip heights; lockup confirmation/status and raw bytes
must also come from the trusted chain source. Restore scripts using the
validated create response or `SwapScript.fromRestored` from [PR #111](https://github.com/kaleidoswap/swap-sdk/pull/111).

To retry a lost broadcast, pass the saved/recovered `SignedSwapSpend` as
`previous`. The helper returns that exact transaction before inspecting new
status, height or fees, and rejects a different swap ID/action. After restart,
rebuild `previous.transaction` with `BtcLikeTransaction.fromHex(saved.hex,
saved.chain)` from [PR #109](https://github.com/kaleidoswap/swap-sdk/pull/109),
retaining the recorded chain/action/path. These companion APIs are delivered by
their separate PRs and must be included in the installed SDK release. Never re-sign simply because
a broadcast response was lost. Apps must serialize concurrent operations per
swap and durably retain the first signed result; a stateless helper cannot
deduplicate two concurrent calls without shared saved state. Treat duplicate
broadcast responses as successful only after independently checking that the
original txid is known on the intended chain.

Bundlers must emit the packaged `vendor/bindings_wasm_bg.wasm` asset referenced
by the generated module.

`SwapClient.forNetwork` resolves the default **KaleidoSwap maker**, which today
serves `"signet"` and `"regtest"` only. `"mainnet"` and `"testnet"` are rejected
rather than silently falling back to a third-party maker — reach one of those by
passing an explicit base URL to `new SwapClient(baseUrl, timeoutSecs?)`. Signet
settles on Mutinynet, so pair it with Mutinynet chain access
(`https://esplora.mutinynet.kaleidoswap.com`), never a testnet3 endpoint: the two
encode addresses identically, so a mismatch raises no error and simply creates
swaps on one chain while funding or watching another.

## Pay-through

`kaleidoswap/pay-through` is a small HTTP client for the maker's
`POST /v2/swap/pay` and `GET /v2/swap/{id}`. It needs no WASM initialization.
The maker must enable both `swap.pay_through_enabled` and
`swap.pay_through_settle_first`. The caller pays the Lightning invoice from
its own wallet. This is a custodial flow. The maker confirms receipt before
sending to the address. A delayed or uncertain payout needs reconciliation
by the maker. The payer cannot rely on a timeout to reverse the payment.

```ts
import { PayThroughClient } from "kaleidoswap/pay-through";

const pay = new PayThroughClient({
  makerUrl: "https://maker.signet.kaleidoswap.com/v2",
});
if (!(await pay.supportsIdempotency())) {
  throw new Error("Maker does not advertise safe pay-through creation retries");
}
const request = {
  destination: recipientAddress,
  invoiceAmount: 100_000,
};
const idempotencyKey = crypto.randomUUID();
// Persist the request, key, maker URL and partner attribution before sending.
// A retry after a timeout or restart must load that same payment intent.
const order = await pay.create(request, { idempotencyKey });
// Persist order privately, then check expiry and current status before approval.
if (order.expiresAt <= Math.floor(Date.now() / 1000))
  throw new Error("Invoice expired");
// Show order.invoice, order.payoutAsset, and order.payoutAmount for approval.
// After the wallet explicitly pays order.invoice:
const status = await pay.status(order.id);
```

The payer's Lightning payment remains held until the maker broadcasts the
address payout. The address payout has no hash lock: the maker controls that
leg. `transaction.mempool` reports broadcast, and `invoice.settled` reports
settlement of the hold. Store `id` and `swapAuth` privately before paying the
invoice.

`create` refuses terms that differ from the request: another destination, a
different `invoiceAmount`, less than the requested `payoutAmount`, or another
`asset`. It also decodes the invoice and refuses one whose amount or payment
hash differs from `invoiceAmount` and `paymentHash`. Amounts use safe JS
integers, and a larger response is rejected rather than rounded.

Requests time out after `timeoutMs` (30 s by default) and take an optional
`signal`. `create(request, { idempotencyKey, signal })` sends the key as an
`Idempotency-Key` header. The optional key must be a canonical UUIDv4 or 64
hexadecimal characters; generate it with a CSPRNG, persist it before sending,
and treat it as a bearer secret because replay can recover `swapAuth`.

Call `await pay.supportsIdempotency()` **before the first create**, against the
same maker deployment. It checks `/v2/version` for `pay_through_idempotency_v1`.
A missing flag returns false. Older makers can silently ignore the key, so a
successful create alone does not establish support. Transport errors propagate;
stop rather than infer support. Mixed-version deployments must route the version
check and all attempts to servers supporting the same capability.

On a supporting maker, recover a lost response with the original persisted
request, key, maker URL and partner authentication:

```ts
const recovered = await pay.create(request, { idempotencyKey });
// Persist recovered privately. Check expiresAt and pay.status(recovered.id)
// before showing its original invoice for approval.
```

Each `create` call makes one POST; the SDK never generates keys or retries
automatically. On `PayThroughApiError.code === PAY_THROUGH_IDEMPOTENCY_IN_FLIGHT`,
retry the identical request and key with bounded backoff (a few attempts over
1–2 minutes). Persistent uncertainty requires operator reconciliation; stop
and keep the intent. Never change keys while a timeout, `5xx`, or in-flight
outcome remains unresolved, and never pay a second invoice to recover it.

The subpath exports `PAY_THROUGH_IDEMPOTENCY_IN_FLIGHT`,
`PAY_THROUGH_IDEMPOTENCY_MISMATCH`, `PAY_THROUGH_IDEMPOTENCY_SCOPE_MISMATCH`, and
`PAY_THROUGH_IDEMPOTENCY_EXPIRED`. Unknown future codes remain strings on the
error. Mismatch requires the original input; scope mismatch requires the original
authentication. `409 idempotency_expired` means the original swap is expired or
no longer awaiting payment: reconcile its saved ID/status and any payment.
If the original intent is certainly expired **unpaid**, a new payment intent
needs a new request and key. Never display an expired recovered invoice.

Preflight rejection leaves a key unused. A known rollback plus confirmed invoice
cancellation releases it for the same-key retry, including a rolling-budget
`429`. Unknown mint/cancellation/commit outcomes remain reserved and do not expire
automatically; a `4xx` alone does not authorize a new key. Without a key, a lost
response leaves creation unknown and must not be retried blindly.

## Arkade Intents corridor

`ARKD` in the maker's catalogue is bitcoin on Arkade, and it is not a
Boltz-shaped route — `createReverseSwap({ to: "ARKD" })` is refused before any
I/O. The maker serves it as an RFQ beside `/v2`, and `IntentsCorridor` speaks
that wire over the same client:

```ts
import { SwapClient, IntentsCorridor, isRfqQuote, newRfqId } from "kaleidoswap";

const corridor = new IntentsCorridor(SwapClient.forNetwork("signet"));
const answer = await corridor.quoteLightningReceive({
  rfq_id: newRfqId(),
  amount_side: "to",
  amount: 12_000, // receive exactly this on Arkade; the price is the free variable
  payment_hash, // sha256 of YOUR preimage, hex
  payout_address, // your Ark address
  payout_pubkey, // your x-only Ark key, hex
});
if (!isRfqQuote(answer)) throw new Error(`refused: ${answer.reason}`);
// answer.profile.invoice is the hold invoice to pay; verify it pays payment_hash
// for exactly answer.from_amount before handing it to a payer.
```

Payloads keep the wire's snake_case and `bigint` amounts on purpose: a quote
from here is the `RfqQuote` that `@arkade-os/swap`'s gates and derivations
take. Funding or claiming the Arkade side needs an Ark wallet — that is the
`kaleidoswap/arkade` venue, whose transport you build from the same URL
with `kaleidoswapHttpTransport("https://maker.signet.kaleidoswap.com/v2")`.

Discovery cards are **unverified**. `corridor.card()` / `client.corridorCard()`
reject unsupported versions (only v0 is understood) and discard unknown fields.
For verification, use `corridor.cardRaw()` / `client.corridorCardRaw()` (Python:
`corridor_card_raw()`): the exact response text preserves unknown fields, member
order and numeric spelling. The maker signs SHA256 of its compact JSON card
**without `sig`**, in the maker's serialization order. Do not hash the entire
response or reserialize the typed record. Use lossless ordered JSON processing
and preserve every field; ordinary JS JSON parsing can round future large
integers. Check the Schnorr signature against `discovery_pubkey` and establish
trust in that identity separately before acting on advertisements. A valid
signature alone is not an endorsement. Each fetch is a separate observation;
verify the raw card you intend to use rather than combining two fetches.

## Supplying the binary yourself

To serve the WebAssembly binary from your own CDN, or as a bundler asset URL,
pass any `WasmSource` (a `BufferSource`, `URL`, `Request`, `Response`, or URL
string):

```ts
await init(new URL("/assets/bindings_wasm_bg.wasm", location.origin));
```

`wasmUrl` points at the packaged binary if you need to copy or re-host it. Under
Node you can also pass it straight to `init` — a `file:` source is read from
disk, since Node's `fetch` rejects that scheme. For a pre-compiled
`WebAssembly.Module`, use `initWithModule` — it is separate from `init` so that
`WasmSource` stays type-safe (`WebAssembly.Module` is an empty interface in
TypeScript's lib, so a union containing it accepts any value).

One case needs an explicit source: bundling the Node entry into a single file, as
a CLI or a serverless artifact does, moves `import.meta.url` away from the
packaged `vendor/`, so the default lookup has nothing to find. Copy
`bindings_wasm_bg.wasm` next to your output and pass it — that failure surfaces
at runtime rather than at build time, so reach for this before you ship a bundle.

SDK operations also require the web APIs used by the selected client, including
`fetch` and WebSocket. Node 22 and newer provide both.

## Recovering a saved transaction

Persist the signed transaction's hex, chain, network and Esplora endpoint
**before** broadcasting. After a restart or a lost broadcast response, rebuild
the transaction and explicitly rebroadcast the same bytes:

```ts
import { BtcLikeTransaction, init } from "kaleidoswap";

await init();
// Load these from the receipt saved before the original broadcast.
const tx = BtcLikeTransaction.fromHex(receipt.hex, receipt.chain);
const txid = await tx.broadcast(
  receipt.network,
  receipt.chain === "bitcoin" ? receipt.esploraUrl : undefined,
  receipt.chain === "liquid" ? receipt.esploraUrl : undefined,
);
```

`receipt.chain` is `"bitcoin" | "liquid"`; network selection is separate.
Native/Python uses `BtcLikeTransaction.from_hex(hex, TransactionChain.BITCOIN)`
or `TransactionChain.LIQUID`. These select the encoding family only: transaction
bytes do not identify mainnet, testnet or regtest. Keep the network in the saved
receipt and select it separately when broadcasting.
The factory performs local decoding only: it does not sign, select fees or
inputs, query the maker, or broadcast. Malformed, truncated, trailing-byte and
noncanonical encodings raise an `InvalidArgument` error. It preserves all
accepted transaction bytes, including witnesses; uppercase hex is accepted
and `hex()` returns lowercase. Store the original txid too if you want to
verify the recovered receipt before sending it.

There is no automatic retry. A lost response does not prove broadcast failed;
check the original txid at the same chain backend and retain the original
transaction. Rebroadcasting identical bytes cannot create another transaction,
but a backend may report that it already knows the transaction. This helper
does not turn that rejection into success or validate that a transaction is
spendable. Never construct a new claim/refund just to retry an uncertain send.

## Swap keys

Swap keys and preimages derive client-side from a wallet mnemonic via BIP85
index 26589 — no key material leaves the caller:

```ts
import { SwapMasterKey } from "kaleidoswap";

const master = SwapMasterKey.fromWalletMnemonic(walletMnemonic, "regtest");
const { publicKey, secretKey } = master.deriveSwapKey(0n);
```

## Typed surface

**Renamed in 0.9.0.** `BoltzClient`, `BoltzWsApi` and `BoltzWsUpdates` are now
`SwapClient`, `SwapWsApi` and `SwapWsUpdates`, and `TxParams` /
`LiquidPsetParams` take `makerBaseUrl` and `makerTimeoutSecs` in place of
`boltzBaseUrl` and `boltzTimeoutSecs`. The old names are gone rather than
deprecated — see [`VERSIONING.md`](../../VERSIONING.md). Passing the old field
name fails naming both spellings.

The client speaks the Boltz protocol and can be pointed at Boltz's own API;
that provenance is recorded in the
[root README](../../README.md#the-swap-engine-boltz-protocol) and the LICENSE,
which is where it belongs rather than in a symbol an integrator types.

See the [maker/upstream support matrix](../../docs/compatibility.md) for the
deliberately retained Rust-only raw routes and the existing native submarine
co-sign helper. `constructCooperativeClaim` is a chain-claim constructor; it does
not expose submarine co-signing. Maker-mediated raw broadcast and Boltz-shaped
BOLT12 management are not exported here and are absent from the KaleidoSwap
public router.

- `SwapClient` — the swap API (create submarine/reverse/chain swaps, pairs,
  fees, quotes, restore).
- `SwapWsApi` / `SwapWsUpdates` — WebSocket swap-status stream.
- `SwapScript` — reconstruct a swap from its creation response, then build
  claim/refund transactions (`constructClaim`, `constructRefund`) or
  caller-funded Liquid PSETs (`prepareLiquidClaim`, `prepareLiquidRefund`).
  Chain swaps claim through `constructCooperativeClaim` instead — the cheaper
  MuSig2 keyspend, partial-signed with the swap's **refund** key rather than its
  claim key. `constructClaim` cannot carry the lockup script that path signs
  against, so a chain swap taking the script path must pass
  `cooperative: false`.
- `SwapMasterKey` — BIP85 swap key and preimage derivation.
- `isKaleidoSwapError` — narrow a rejection to its stable `code`.

`swap()`, the three create methods, `swapRestore()` and `swapRestoreIndex()` use
public DTOs generated from the Rust/serde definitions. Types such as
`CreateReverseRequest`, `CreateReverseResponse`, `GetSwapResponse` and
`SwapRestoreResponse` can be imported from this package. Node, browser and raw
WASM declarations carry the same types; the packaged `dist/index.d.ts` also
documents the hand-written helpers.

Restore entries carry the literal `type` discriminator (`"submarine"`,
`"reverse"` or `"chain"`), with optional claim/refund details. A missing or null
Rust `Option` becomes `undefined` in responses. Maker status responses preserve
payout progress and payment audit events. Event `data` is `unknown`: narrow it
before reading fields. JSON integer encodings inside `data` arrive as `bigint`, including
small values; floating-point encodings arrive as `number` (`2` becomes `2n`,
while `2.5` stays `2.5`). Narrow for both
forms as appropriate. These values are not JSON-serializable as-is:
`JSON.stringify(event.data)` can throw; use `toJson(event.data)` for persistence.
Native bindings expose that open audit value as JSON text.

Every rejection produced after an argument reaches the Rust binding is an `Error`
carrying a `code`. Input the binding rejects — a mistyped string argument, an
unparseable key or preimage, or a request object missing a required field — uses
`InvalidArgument` and names the argument or field. Failures from the swap engine
carry their own code; binding-internal failures use `Internal`.

Values rejected earlier by wasm-bindgen's generated ABI glue remain native
JavaScript errors. In particular, passing a `number` where a declared `bigint` is
required throws `TypeError` before Rust can attach a code.

## L-USDT swaps

`createSubmarineSwap(network, request, rgbContractId, rgbMaxHtlcSat, lusdtAssetId)`,
`createReverseSwap(network, request, rgbContractId, lusdtAssetId)` and
`createChainSwap(network, request, lusdtAssetId)` take the L-USDT asset id as a
local pin, in the same way `rgbContractId` pins an RGB contract. It is never
sent to the maker. On `mainnet` it may be omitted: the canonical Liquid USDt is
used, and any other value is refused. On `testnet` and `regtest` USDT is issued
per deployment, so the pin is required and a missing one is refused before any
request reaches the maker. The maker's pair card is fetched and cross-checked
against the pin, but is never the source of the asset: a maker advertising
another asset as L-USDT is refused.

## USDT-RGB swaps

`createSubmarineSwap(network, request, rgbContractId)` supports `USDT-RGB → BTC`;
`createReverseSwap(network, request, rgbContractId)` supports `BTC → USDT-RGB`.
The third argument pins the expected contract locally. It is required for RGB
before any POST and is not sent to the maker; BTC/Liquid calls may omit it.
Pair cards do not identify the contract. RGB chain swaps are unsupported.

The wallet uses rgb-lib to fund a submarine HTLC, or accept the maker's lock
consignment for a reverse swap. The SDK validates the Bitcoin HTLC and RGB lock
instructions, but rgb-lib validates the asset proofs. `rgb.amount` is in contract
units (six decimals for USDT-RGB); `rgb.htlcSat` is Bitcoin satoshis.

Lock consignments move over the maker API, not an RGB proxy. A submarine taker
locks with no transport endpoint and posts the consignment with
`client.postSubmarineRgbLock(swapId, { consignment, txid, vout }, swapAuth)`. A
reverse taker reads the maker's with `client.getReverseRgbLock(swapId, swapAuth)`
and accepts it with rgb-lib's `accept_htlc_consignment`.

Reconstruct the validated response using `SwapScript.fromReverse` or
`fromSubmarine`, then call `prepareRgbClaim` or `prepareRgbRefund` with:

```ts
const spend = await script.prepareRgbClaim({
  outputAddress: rgbWalletReceiveAddress,
  funding: { kind: "htlcValue", feeRateSatVb: response.rgb.claimFeeRate },
  maxFee: 10_000n,
  swapId: response.id,
  makerBaseUrl,
  network: "regtest",
  bitcoinEsploraUrl,
  lockupTxHex,
});
```

The payout address must correspond to an RGB wallet witness receive. For a
caller-funded refund, use `{ kind: "callerInputs" }`, add BTC inputs/change, and
retain the new spend from `spend.fund(fundedPsbt)`. Its `template()` contains the
frozen funded PSBT and current HTLC input index. Fund before coloring or signing.

Pass the template to rgb-lib's `psbt_op_prepare_with_expiry`, assigning the asset
amount to `paymentOutputIndex`, then return its PSBT and actual allocations to
`finalizeClaim(coloredPsbt, keysSecretHex, preimageHex)` or
`finalizeRefund(coloredPsbt, keysSecretHex)`. These return a signed PSBT and an
optional `BtcLikeTransaction` (`null` while wallet inputs remain unsigned).
Preserve the HTLC witness when signing the remaining wallet inputs. Free spend
and transaction handles after use.

The wallet retains its operation ID and completes `psbt_op_mark_broadcast`,
broadcast, `psbt_op_apply` and `psbt_op_provide_receive_consignment`. A Bitcoin
broadcast alone does not complete the RGB wallet receive. Reverse swaps have no
`transaction.confirmed` event: enforce the lock confirmations through the chain
and rgb-lib before claiming. Refunds wait for the timeout; claims must confirm
before it. Insufficient HTLC sats produce `rgb_fee_input_required`; prepare with
caller inputs instead.

See [the wallet adapter example](examples/advanced/rgb_htlc.ts) and
[the RGB swap guide](../../docs/rgb-swaps.md). The adapter is a coordination example;
the [native regtest example](../../regtest/rgb/README.md) records actual RGB wallet validation.

Submarine BTC collateral is capped at 1000 sats by default, independently of
`maxFee`/`max_fee`. The maker receives all of it on a successful claim. Choose
any larger cap locally before reading the response: pass `rgbMaxHtlcSat` as the fourth argument to `createSubmarineSwap`.
The cap is never sent to the maker. RGB spend preparation requires the actual
colored lock transaction; address discovery can select unrelated BTC outputs.
Before paying a reverse invoice, compare its `claimFeeRate` with your current
fee estimates and remaining timeout; reject an inadequate quote. If fees rise,
use a higher spend rate and wallet BTC inputs when needed. A maker fee quote
does not guarantee confirmation before the timeout. Contract-id chunk dashes
are cosmetic; pin a valid id from your trusted wallet or asset registry.

## Partner attribution and the partner fee — `createKaleidoMakerClient`

A partner's key from the KaleidoSwap partner panel — `kld_test_…` for signet
and staging, `kld_live_…` for mainnet and production — attributes the swaps a
client creates to the partner and carries the partner's fee, set on the key in
the panel. Without one, `SwapClient` behaves exactly as before: public price,
unattributed swaps.

The key is a **public partner identifier**: ship it in the bundle as a build
constant. It works in a page, a Web, shared or service worker, a browser
extension, React Native and Node alike. It never gives a lower price, higher
limits or a rate-limit budget of its own, so anyone who reads it out of the
bundle gains nothing.

```ts
import { init, createKaleidoMakerClient } from "kaleidoswap";

// Public: safe to commit and to bundle.
const KALEIDOSWAP_PARTNER_KEY = "kld_live_…";

await init();
const client = createKaleidoMakerClient({
  makerUrl: "https://maker.kaleidoswap.com/v2",
  apiKey: KALEIDOSWAP_PARTNER_KEY,
});

client.apiKeyEnvironment; // "live"
client.apiKeyId; // the key id the partner panel shows
```

The result is an ordinary `SwapClient` — every route works the same way — that
sends the key as `Authorization: Bearer …` on every request to `makerUrl`, and
only to `makerUrl`. That includes the pair cards: a keyed card's
`fees.percentage` already includes the partner fee (`fees.partnerPercentage` is
that fee) and its `pairHash` covers it, so compute amounts from `percentage` as
before and pass the keyed card's hash to the create.

The partner fee comes only from the key. There is no per-request fee option,
and the SDK sends no Boltz `extraFees`.

The other entry points take the same key:

```ts
const kaleido = await createKaleidoSwap({
  network,
  store,
  signer,
  apiKey: KALEIDOSWAP_PARTNER_KEY,
});
// quote.fees: { maker, miner, partner }

new PayThroughClient({
  makerUrl,
  lightningNetwork,
  apiKey: KALEIDOSWAP_PARTNER_KEY,
});
// created.fees: { protocol, network, swap, partner }
```

**What the maker answered.** A key the maker does not recognise — unknown,
revoked, or for the other environment — is not an error: the maker answers with
the public price and creates the swap unattributed, so an app with a rotated
key keeps swapping. `client.lastAttribution` (and `kaleido.lastAttribution`,
`payThrough.lastAttribution`, a pay-through create's `attribution`) is what the
maker answered in `X-Kaleido-Attribution`: `"api_key"` when it priced or stored
the request for the key's partner, `"none"` when it did not recognise the key.
A page on another origin can read it only where the maker's edge exposes the
header.

The key authorizes nothing: no claim, no refund, no fund movement and no panel
access. The per-swap `swapAuth` below stays separate and unchanged.

`makerUrl` must be `https` unless it is a loopback address, since over plain
HTTP anything on the path could strip or replace the key. A value that cannot
be a key is rejected here.

Redirects are declined under `fetch` as on a server. The SDK issues every maker
request with `redirect: "error"`, so a `3xx` away from the maker fails the call
without being followed: neither the key nor a per-swap `swapAuth` reaches the
origin a `Location` named. The browser reports a refused redirect, a CORS
failure and a network error as one and the same `TypeError`, so the error names
all three.

## `swapAuth` — persist it with the swap

Every create response from the KaleidoSwap maker carries a `swapAuth`: a
per-swap credential, issued **once**, that authorizes accepting a chain-swap
re-quote. Store it with the swap, and treat it as secret — it is the taker's
full capability over that swap. It is a plain property of the create response,
so `console.log(swap)` puts it in your logs; log `swap.id` instead.

```ts
import { toJson } from "kaleidoswap";

const swap = await client.createChainSwap("regtest", req);
// `toJson`, not `JSON.stringify`: a create response carries bigint amounts that
// `JSON.stringify` throws on, and the throw would land on the one step whose
// whole purpose is not losing the credential. See "Lossless integer values"
// below; `swapAuth` is a plain string and survives either way.
await store.put(swap.id, toJson(swap)); // swapAuth included — never re-issued

// Later, possibly in another session:
const saved = JSON.parse(await store.get(swapId));
const quote = await client.quote(swapId);
await client.acceptQuote(swapId, quote.amount, saved.swapAuth);
```

Accepting a re-quote commits the maker's payout at the re-quoted amount, so the
maker authorizes it with the credential rather than with the swap id — the id
travels through status polls, `/v2/ws`, webhooks and logs, and is no secret.
Without it the call is rejected `401 invalid_swap_auth`, and no other route
resolves the re-quote: the swap sits until it expires into its refund path.

Reading a re-quote (`quote()`) needs no credential, so seeing one says nothing
about being able to accept it.

Nothing re-issues a lost `swapAuth` — `swapRestore()` authenticates with an XPUB
alone and does not return it. Recovery is an operator action, not a client one.

Pass `undefined` only for a maker that issues none: upstream Boltz declares no
auth on this route, which is why the field is optional on both sides.

## Lossless integer values

Amounts cross the WASM boundary as `bigint`. Use the exported `toJson` helper
when serializing SDK responses:

```ts
import { toJson } from "kaleidoswap";

console.log(toJson({ amount: 1000n }));
```

This applies to arguments as well as responses, and the declared type is the rule
to follow — it differs by where the value crosses the boundary.

A parameter declared `bigint` is passed on the wasm-bindgen ABI, which accepts a
`BigInt` and nothing else, so it needs the `n` suffix:

```ts
master.deriveSwapKey(0n); // ok
master.deriveSwapKey(0); // TypeError: Cannot convert 0 to a BigInt
```

`tsc` rejects the plain-number form ahead of that throw. The same applies to any
other `bigint` argument, such as the `SwapClient` constructor's `timeoutSecs`.

64-bit fields inside swap request objects accept `bigint | number`, because
serde deserializes those objects. Use BigInt for values above
`Number.MAX_SAFE_INTEGER`; unsafe Numbers are rejected before sending the create
request. Optional request fields also accept `null`.

64-bit response fields are always `bigint`, including amounts, event timestamps,
`createdAt` and the restore index. Rust `u32`/`u8` fields remain `number`, such as
restore key indices, output indices and reverse/chain timeout heights. Submarine
timeout height is a Rust `u64` and therefore `bigint`.

## Swap DTO generation and maker schema checks

From the repository root, run `make generate-swap-types` after editing a Rust DTO.
`make check-swap-types` regenerates the declarations with pinned `ts-rs` and
rejects differences. Package CI runs this check and
`node packages/typescript/scripts/check-swap-schema.mjs` against the committed
`tests/fixtures/maker-swap-schema.json` snapshot. The checker validates routes, supported fields,
required fields, references, integer representations and restore discriminators. Its explicit exceptions
cover upstream Boltz extensions and maker routes this SDK does not expose, such
as BOLT12 offer creation and legacy flat/Arkade chain responses.

Maintainers with access to the maker source can refresh or check the snapshot:

```bash
uv run scripts/checks/update_maker_swap_schema.py --check
uv run scripts/checks/update_maker_swap_schema.py --revision main
node packages/typescript/scripts/check-swap-schema.mjs
```

Review snapshot changes together with the Rust DTOs and any compatibility
exceptions. CI always validates the pinned snapshot. Live upstream drift
detection is a separate, owner-triggered **Maker schema drift** workflow. It
checks trusted default-branch scripts and scopes `MAKER_SCHEMA_READ_TOKEN`
(read-only maker Contents access) to its single live-check step. Required PR
builds never receive that token or depend on moving maker `main`; they always
check the pinned contract. Run the manual workflow after deployment/schema
changes or refresh locally with authenticated read access as above.

## Arkade Intents venue (`kaleidoswap/arkade`)

An optional subpath serving the Arkade Intents RFQ routes
(`arkade:BTC ↔ lightning:BTC`) against any solver card. Opt-in by design:
it peer-depends on `@arkade-os/sdk` and `@arkade-os/swap`, which a
Boltz-only consumer never installs.

```ts
import {
  ArkadeIntentsVenue,
  InMemoryArkadeSwapStore,
} from "kaleidoswap/arkade";

const venue = new ArkadeIntentsVenue({
  wallet,
  arkServerUrl,
  transport,
  store,
});
const { address, fundAmountSats } = await venue.prepareLightningSend({
  invoice,
});
// The recovery record is persisted BEFORE this returns. Funding is the
// quote acceptance:
const txid = await wallet.send({ address, amount: fundAmountSats });
await venue.notifyFunded(record.id, txid);
```

Drive `venue.reconcile()` from your own scheduler (MV3 `chrome.alarms`, a
node interval) — one evidence-driven pass that claims funded receives,
refunds matured sends, and resolves records from chain evidence. The venue
owns no timers and trusts no relay status message.

## RGB cooperative submarine refunds

A maker advertising `response.rgb.cooperativeRefund === "rgb-coop-refund-v1"`
can co-sign an early refund using the existing submarine `/refund` endpoint.
The caller's RGB wallet owns funding, coloring and operation recovery:

```ts
import { getRgbRefundPartialSig } from "kaleidoswap";

const prepared = await script.prepareRgbCooperativeRefund(params);
// Add native SegWit BTC fee inputs if required; color the frozen template
// with your trusted RGB wallet and persist its operation before signing.
const session = prepared.beginCooperativeRefund(
  colored,
  refundKey.secretKey,
  swap.id,
);
const reply = await getRgbRefundPartialSig(
  client,
  swap.id,
  session.request(),
  swap.swapAuth,
);
const finalized = session.complete(reply, refundKey.secretKey);
// Wallet signs remaining fee inputs, persists the signed PSBT/transaction,
// broadcasts and reconciles the RGB operation and receive consignment.
```

`complete` permits one completion; a cryptographic verification failure also
consumes the session. An identical request can
recover the maker's stored reply; after a client restart, create a fresh session
for the same persisted colored transaction. Secret nonce material is never
serialized. The SDK verifies allocations from the trusted local wallet; the
maker independently validates the actual RGB proof and chain prevouts.

The SDK refuses this path when the capability is absent. The existing colored
CLTV refund remains the escape path; changing locktime creates another
transaction and requires a new wallet operation after safe reconciliation.
V1 supports submarine refunds only, one colored transaction per swap, and no
cooperative RBF or automatic fallback after ambiguous broadcast.

## Development checks

Build fresh WASM bindings from the repository root before running the package
checks:

```sh
make wasm-pack-build
cd packages/typescript
npm ci
npm run typecheck
npm run lint
npm run format:check
npm test
npm run smoke:package
npm run smoke:browser-package
```

`smoke:browser-package` loads the packaged browser entry in headless Firefox, so
it needs `firefox` on `PATH` — point `BROWSER_BIN` at the binary if it lives
elsewhere (on macOS,
`/Applications/Firefox.app/Contents/MacOS/firefox`). Both smoke scripts pack a
throwaway tarball when given no argument, or check a supplied one:
`npm run smoke:package -- path/to/package.tgz`.

### Recovering swap authorization

Discover swaps with `SwapMasterKey.restore(client, gapLimit?)` and the highest
known key index with `SwapMasterKey.restoreIndex(client, gapLimit?)`. Both use
the account xpub returned by `masterXpub()` with derivation path `"m"`, matching
`deriveSwapKey(index)`. If calling `client.swapRestore` or
`client.swapRestoreIndex` directly with that xpub, explicitly pass `"m"` as the
second argument; the maker's root-xpub default otherwise searches different
keys and can return no swaps. Keep the wallet's saved highest allocated index:
these discovery calls are bounded by the gap limit and are not a guarantee that
an empty result makes previously used indices safe to reuse.

```ts
const restoredSwaps = await master.restore(client);
const restoredIndex = await master.restoreIndex(client);
```

Save `swapAuth` from the create response with the swap receipt. KaleidoSwap
cooperative refunds require it in `TxParams`:

```ts
await script.constructRefund({ ...params, swapAuth: receipt.swapAuth });
```

After seed-based recovery, `swapRestore` discovers records but does not return
credentials to an xpub holder. Recover each credential with a restored taker
key, then save it in the receipt:

```ts
// Submarine example: restore keyIndex is a u32 (JS number), while derivation
// accepts a u64 (JS bigint).
const keys = master.deriveSwapKey(BigInt(restored.refundDetails.keyIndex));
const swapAuth = await client.recoverSwapAuth(restored.id, keys.secretKey);
await script.constructRefund({ ...params, swapAuth });
// For a restored chain swap, the same credential authorizes acceptQuote:
await client.acceptQuote(restored.id, quote.amount, swapAuth);
```

Use the refund key for submarine swaps, the claim key for reverse swaps, or
either taker key for chain swaps. This requires maker's signed recovery
endpoints; upstream Boltz does not implement them and needs no `swapAuth`.

Makers limit how often credentials are recovered. `recoverSwapAuth` waits out a
`429` for up to a minute, so recover several swaps one after the other and
expect about twenty seconds for each after the first.
