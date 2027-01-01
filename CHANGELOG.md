# Changelog

All notable changes to this project will be documented in this file.

It covers KaleidoSwap SDK, and the GitHub release notes are taken from it. The
SDK is a fork of [`boltz-rust`](https://github.com/SatoshiPortal/boltz-rust).
Upstream changes that a release brings in are listed here with that release.
For upstream's own history, see
[`CHANGELOG.upstream.md`](CHANGELOG.upstream.md), its release notes up to the
fork, and the
[current `boltz-rust` changelog](https://github.com/SatoshiPortal/boltz-rust/blob/trunk/CHANGELOG.md).
The two projects number their versions separately, and an upstream release is
not necessarily part of this SDK.

## [Unreleased]

### BREAKING — Removed: the pay-through client

Every swap this SDK creates is atomic. Pay-through was not a hash-locked swap,
so its client is gone:

- TypeScript: the `kaleidoswap/pay-through` entry point with everything it
  exported: `PayThroughClient`, `PayThroughApiError`, the `PayThrough*` types,
  the `PAY_THROUGH_*` codes, `LightningNetwork`, `decodeBolt11` and
  `bolt11Network`.
- `Protocol` loses its pay-through value: `Protocol::PayThrough` in Rust,
  `Protocol.PAY_THROUGH` in Python, its React Native equivalent, and
  `"pay-through"` in TypeScript. No quote ever carried it.

To pay out to an address from Lightning, create a reverse swap and claim it to
that address (`createReverseSwap`, or a `KaleidoSwap` swap from Lightning). For
a payout on Arkade, use the corridor (`kaleidoswap/arkade`).

The `payout` field of a swap's status and its `SwapPayoutStatus` type are gone
from every package: only pay-through orders carried them.

### Added

- Python and React Native: `CreateReverseRequest` and `CreateChainRequest`
  accept `claim_fee_output`, which the TypeScript package already did. It asks
  the maker's L-USDT lockup to also pay L-BTC to the same HTLC, so the claiming
  wallet needs no L-BTC for the fee.
- Rust: `BoltzApiClientV2::create_submarine_swap`, `create_reverse_swap` and
  `create_chain_swap` create a swap and check the maker's answer against the
  request, the caller's asset pins (`CreatePins`) and the accepted pair card.
  `Currency` parses from its symbol, and `Error::InvalidArgument` reports a
  request refused before anything was sent.

### Changed

- `bindings-wasm` is split into the modules the `bindings` crate uses
  (`boltz`, `corridor`, `rgb_onchain`, `lnurl`, `network`, `swap`, `util`,
  `kaleidoswap`), plus `convert` for values and errors crossing into JS. The
  generated JavaScript and TypeScript API is unchanged.
- Every binding creates swaps through those shared Rust methods instead of its
  own copy of the checks, so each now runs all of them. TypeScript refuses a
  reverse swap that sets both `invoiceAmount` and `onchainAmount`, or neither
  and no `invoice`, before contacting the maker. Python and React Native make
  that check before looking up the accepted pair card rather than after.
- The on-chain BTC <-> USDT-RGB swaps are named `rgb_onchain` instead of
  `atomic`, in every language: every swap in this SDK is atomic, so the old name
  did not say which kind these are. Rust: `kaleidoswap::rgb::onchain`, beside the
  RGB HTLC swaps in `kaleidoswap::rgb::htlc` (whose old paths in `swaps::rgb` are
  unchanged). TypeScript: `RgbOnchainSwaps`, `RGB_ONCHAIN_BTC_TO_USDT_RGB` and
  `RgbOnchain*` types. Python and React Native: `SwapClient.rgb_onchain_pairs`,
  `rgb_onchain_quote`, `rgb_onchain_request`, `rgb_onchain_complete` and
  `rgb_onchain_swap`, with `RgbOnchain*` types. The maker's routes, pair ids and
  JSON are the same. Refusal messages now say "on-chain RGB" where they said
  "atomic"; match on the error code, not the text.
- Every language has the same examples, under the same names, with the same
  settings and signet as the default network. Added: `pairs`, `chain`, `rgb_htlc`
  and `rgb_onchain` in Rust; `pairs`, `lusdt_submarine`, `lusdt_reverse` and
  `rgb_onchain` in Python; `chain`, `lusdt_submarine` and `lusdt_reverse` in
  TypeScript; all of `advanced/` in React Native. The Python ones no longer
  prompt or use throwaway keys. The TypeScript `reverse` pays on-chain BTC, and
  its `submarine` refunds in the same run instead of through `--refund`. Files
  lose their numbers (`01-pairs.ts` is `pairs.ts`), `corridor_quote` is `corridor`
  and `rgb_spend` is `rgb_htlc`. `make check-binding-parity` fails when the sets
  differ.
- Repository layout, with no change to any package: the RGB regtest harness moved
  from `examples/rgb-regtest` to `regtest/rgb`; the manual probes `signet_smoke`,
  `kaleido_attribution_probe` and `multiout_battletest` moved to
  `examples/probes`, and still run by the same name; `scripts/` is split into
  `scripts/release` and `scripts/checks`; the React Native example helper
  `simple/kaleido.ts` is `simple/common.ts`.
- The TypeScript package's source moved from `typescript-sdk` to
  `packages/typescript`, beside `packages/react-native`. The published npm
  package is unchanged.
- Rust: the partner key and attribution types are in `kaleidoswap::partner`
  instead of `kaleidoswap::kaleido`, which read like the high-level
  `kaleidoswap::kaleidoswap`. The old path still works and is deprecated.
- Rust internals: the high-level API is split into one file per concern under
  `src/swaps/kaleidoswap/`, and what this SDK adds to upstream's `boltz.rs` is
  in modules under `src/swaps/boltz/`. Every public path is unchanged.
- The Python package's source moved from `bindings/python` to `packages/python`.
  The published wheel and import names are unchanged.

### Deprecated

- Every `atomic` name above: `kaleidoswap::atomic`, `BoltzApiClientV2::atomic_*`,
  `AtomicSwaps`, `ATOMIC_*`, `Atomic*`, and the `atomic*` methods of `SwapClient`
  (`get_atomic_pairs` and `get_atomic_swap` in Python). They still work and
  forward to the new ones. Python raises a `DeprecationWarning`.

### Changed — documentation

- `CHANGELOG.md`: the `[0.20.0]` section lists the `pairHash` requirement of
  the create calls and the `PreparedLiquidSpend::new` change as breaking, says
  how each binding finalizes a Liquid claim, and gains the status stream and
  CI workflow entries.
- `CHANGELOG.md` and the README say which changelog covers KaleidoSwap SDK and
  where to read the one of upstream `boltz-rust`.

## [0.20.0] - 2026-12-29

### BREAKING — swap clients, stores and recovery

- Maker constructors now return errors for invalid endpoints. They require
  HTTPS outside loopback and derive the WebSocket endpoint from the parsed URL.
  Reconnects use capped, jittered backoff.
- Custom swap stores must implement atomic create-if-absent. Restoration
  checks the configured maker and network. Recovery proofs now use the v2
  transcript with the canonical maker API base and require a compatible maker.
- TypeScript, Python and React Native: creating a swap with a `pairHash`
  (`pair_hash`) requires that the same client instance has read that pair card
  before, with its call for the submarine, reverse or chain pairs. The create
  calls no longer fetch the card to check the hash, and return an error when
  the client has not read it. Creating without a `pairHash` is unchanged.
- Finalizing a prepared Liquid claim rechecks the chain before consuming the
  prepared claim. `finalize_claim` is `async` in Rust and `finalizeClaim`
  returns a promise in TypeScript. In Python and React Native it stays a
  synchronous call, which now blocks on that network read.
- Rust: `PreparedLiquidSpend::new` builds refunds only and returns an error for
  `SwapTxKind::Claim`. Prepare a claim with `SwapScript::prepare_liquid_claim`.
- `SwapFlows::sign_claim` takes a `ClaimAttempt` instead of a fee rate.
- `SwapFlows` requires `lockup_outputs`, and `AddressSpend` lists the outputs
  a transaction spends.
- `SwapRestoreType::Unknown` takes a swap type this version does not know, so
  one such entry no longer fails the whole restore. A `match` on the enum needs
  the new arm, and the TypeScript union gains `"unknown"`.
- Esplora clients follow no redirect, read at most 32 MiB of a response, report
  a failed read with its HTTP status, and check that a transaction is the one
  they asked for. An Esplora URL that redirects must be replaced by its target.

### Added

- `regtest/nodes.sh` starts a Bitcoin and a Liquid regtest node, each with
  its Esplora, for the `regtest_nodes` tests: claim replacement and refunds
  of the high-level layer, without a maker or a Lightning node. They are
  ignored by default.
- Submarine pair cards' fees carry `hop_partner_percentage` /
  `hopPartnerPercentage`: what the maker charges in place of
  `partner_percentage` when the swap pays the invoice of a reverse swap created
  on the same maker with the same key. `None` when the maker publishes no such
  rate. Rust code that builds `SubmarineFees` as a literal must set the field.
- `validate_submarine_refund_timeout` / `validateSubmarineRefundTimeout`
  (Rust `CreateSubmarineResponse::validate_refund_timeout`): the refund-timeout
  check `KaleidoSwap::start` already runs, for callers of the low-level API.
  Run it with a trusted tip before funding a submarine lockup.

### Changed

- High level: an L-BTC to Lightning quote takes the service fee on the amount
  deposited, as the maker does, instead of on the invoice. The quoted amount
  is a few sats higher, and the swap no longer stops with `LOCKUP_MISMATCH`.
- `recover_swap_auth` / `recoverSwapAuth` waits when the maker answers `429`
  and sends the same request again, for up to a minute per call.
- `validate_chain_timeout_headroom` / `validateChainTimeoutHeadroom` also
  refuse, on mainnet, a lockup whose refund timeout lies more than fourteen
  days ahead.
- Dependencies: `serde_json` 1.0.157; `serde`, `serde_core` and
  `serde_derive` 1.0.230, `pin-project-lite` 0.2.19 and `chacha20` 0.10.2,
  replacing yanked releases in `Cargo.lock`.
- `examples/rgb-regtest` builds again: its reverse create sets the
  `claim_fee_output` field `CreateReverseRequest` gained in 0.19.0. Its
  `Cargo.lock` records the SDK at 0.20.0.
- High level: a submarine swap the maker reports as paid or claimed is
  `Settled` only once a transaction spends its lockup. While nothing does,
  it stays `Claiming`, and is refunded once the refund timelock matures. A
  refund already broadcast is followed on the chain whatever the maker
  reports.
- High level: once a submarine swap's refund timelock has matured, a lockup
  nothing has spent is refunded on what the chain shows, whatever status the
  maker reports and also when it does not answer. `refund` does the same in
  any phase. While the maker does not answer, a confirmed spend of the lockup
  ends the swap: `Refunded` when it is ours, `Settled` when it is the maker's.
- High level: a submarine swap the maker reports as refunded is `Refunded`
  only once a refund confirms or the lockup is spent; funds still there are
  refunded.
- High level: an unconfirmed Bitcoin claim is replaced by one at a higher
  rate once the current estimate is over 10% above its own, within the fee
  limit of a claim already under way. A claim the mempool dropped is signed
  again.
- High level: the default safety margin before the timeout applies until the
  preimage first leaves the device, which the record now notes right before
  it happens. From then on the claim is tried until something spends the
  lockup. A saved claim that was never sent is not sent within the margin.
- High level: every deposit at a submarine swap's lockup address can be
  refunded (#206). A swap is `Refunded` only once nothing refundable is left
  there. On a swap that already ended, `Settled` too, `refund` takes back
  another deposit or one that arrived late; after the maker's claim, once the
  timelock matures. A swap whose lockup the maker also claimed ends `Settled`.
- Bitcoin: a refund of several deposits leaves out those another transaction
  already spends, and those still unconfirmed while another is confirmed.
- High level: a reverse swap reads the claim fee before it hands out the
  invoice. `start` returns `FeeTooHigh` when the claim would be over the fee
  limit, and `ChainUnreachable` when the estimate cannot be read.
- High level: a reverse swap whose claim was never started is `Failed` once
  its lockup times out, whatever the maker reports and also when it does not
  answer. The timeout is read after the maker's status: before a
  first claim, and when the status changed nothing.
- High level: a claim already under way is broadcast even when the store
  cannot save it first.
- High level: a refund the mempool dropped is signed again.
- High level: a spend of the lockup counts as this swap's own only when it
  pays nobody else. A submarine swap whose lockup the maker took is `Settled`
  also when the maker reports a refund.
- High level: the higher fee limit of a claim under way applies once the
  preimage may have left, not to a claim that was only saved.
- Liquid: a refund of a non-policy asset such as L-USDT returns the amount
  its lockup actually holds, as BTC and L-BTC refunds already do. Refund
  selection, `PreparedLiquidSpend::new` and `prepare_liquid_refund` no
  longer require the quoted amount; a lockup of zero is still refused, and
  the funded PSET must pay exactly what the lockup holds. Claims still
  require the exact amount (#205). Among several outputs at the lockup
  address, a Liquid refund takes the one of the quoted amount, and without
  one the largest, instead of the first.
- Swap creation uses the pair terms retained by that client. A `pairHash`
  fixes the rate, percentages and assets; limits and miner fees follow the
  client's latest read of the pair. The client keeps the 256 most recently
  served cards of each route. Lightning send quotes are checked against the
  requested invoice and amount.
- Rust and TypeScript: dropping the last handle of a status stream
  (`BoltzWsApi`, `SwapWsApi` in TypeScript), or freeing it with `free()`, stops
  its running loop. Before, only `shutdown()` / `close()` did.
- Maker requests have a deadline of 60 seconds when the caller sets none
  (`boltz::DEFAULT_MAKER_TIMEOUT`).
- `CreateChainResponse::validate_amounts` checks the lockup leg's `bip21`, as
  `CreateSubmarineResponse::validate_amounts` does.
- `submarine_cooperative_claim` checks the preimage against the swap script as
  well as the invoice.
- `check_direct_transaction` checks the payment before it broadcasts it, and
  returns an error for a script that has no amount to check it against.
- `SwapScript::reverse_from_swap_resp` returns an error, instead of panicking,
  when the on-chain amount is below the claim fee.
- LNURL-pay refuses an invoice that has expired.
- LNURL and maker HTTP responses are read incrementally with protocol-specific
  size limits on native and browser targets.
- `kaleidoswap-react-native`: the postinstall script unpacks the native
  archives with `yauzl` 3.4.0 instead of `extract-zip` 2.0.1. It writes only
  regular files and directories, and fails the install on a symlink entry or
  one whose path leaves the package directory.
- Release: the tag workflow's preflight refuses a commit on which a check
  that `trunk` requires did not pass (`scripts/check_commit_checks.py`). A
  rehearsal runs the same read against the `trunk` tip without failing on
  it.
- CI: the build, lint and test workflows pin their actions to commits and run
  with a read-only token, and Dependabot proposes weekly updates for the
  GitHub Actions, Cargo and npm dependencies.
- The regtest test relay (`regtest/proxy`) listens on loopback, relays only to
  the regtest bitcoind, elementsd and LND, answers only pages served from the
  local machine, and no longer logs request headers or bodies. Its
  dependencies move to Flask 3.1.3, flask-cors 6.0.5, requests 2.34.2,
  gunicorn 27.0.1 and Werkzeug 3.1.9.

### Changed — documentation

- `CHANGELOG.md` lists everything 0.19.0 shipped: the rgb-regtest maker and
  lockfile entries and the `docs/rgb-swaps.md` guide move from
  `[Unreleased]` into `[0.19.0]`, which also gains the `Cargo.lock`
  dependency updates and names the maker commit the workflow builds.
- `docs/releasing.md` no longer names a stale latest release tag or asserts
  the state of the `release` environment's administrator bypass; it says to
  read both before releasing.
- Every README opens with a short `KaleidoSwap` quickstart (quote, start,
  follow, resume at startup) before the engine material, and the root README
  gains a table of which routes `KaleidoSwap` serves and where each binding
  reaches the engine for the rest. The Rust quickstart now compiles, and the
  install table no longer names a release or a toolchain version.
- New `simple/resume` examples for Rust (`cargo run --example simple_resume`)
  and Python.

### Changed — packaging

- The macOS arm64 Python wheel is cross-compiled on an Intel macOS runner
  and installed on a native arm64 runner before a release is sealed. The
  React Native Android libraries are built on Linux; the iOS build refuses
  any generated source that differs from the Android build's copy. The
  published file names and platform tags are unchanged.
- `nix build` works again, with updated flake inputs, which no longer cover
  Intel Macs. The dev shell provides `wasm-pack` and a wasm-capable compiler.

### Changed — React Native

- `kaleidoswap-react-native/arkade` re-exports `kaleidoswap/arkade` instead of
  the deprecated `@kaleidorg/swap-sdk/arkade`. The optional peer dependencies
  are now `kaleidoswap`, `@arkade-os/sdk` and `@arkade-os/swap`, with the
  `@arkade-os/*` ranges of the `kaleidoswap` package.

## [0.19.0] - 2026-12-18

### Changed

- The default Bitcoin Esplora for `Signet` now uses
  `https://esplora.mutinynet.kaleidoswap.com`. Settlement stays on Mutinynet.
- TypeScript: the `kaleidoswap/arkade` venue's optional peers are capped at
  `@arkade-os/sdk <0.5.22` and `@arkade-os/swap <0.1.24`. Those releases
  remove `requestLightningSend` and `requestLightningReceive`, which the venue
  calls; sdk 0.5.21 and swap 0.1.23 are the last that provide them, and the
  dev pins move to those versions. Against those versions the venue treats an
  asset swap record without `offerHex` (a directed offer) as `indeterminate`
  when classifying its deposit spend and refuses to cancel it, and rebuilds a
  lockup's VHTLC v2 script from the record when the manager hands it another
  script shape.
- TypeScript: the `kaleidoswap/arkade` venue rebuilds a tracked swap with the
  claim, refund and lockup-spend txids under the names the swap manager
  reads (`claimTxid`, `refundTxid`, `lockupSpendTxids`). They were set under
  older names and dropped, so after a restart the venue lost a recorded claim
  or refund txid.
- High level: `start` refuses a reverse swap whose invoice carries a magic
  routing hint (it sends no address signature, so none is expected; new
  `magic_routing::ensure_no_magic_routing_hint`), and a submarine swap whose
  refund timeout is not ahead of the lockup chain's tip, read from the
  configured chain client; on mainnet the timeout must also be within
  fourteen days. A submarine `start` now fails with `ChainUnreachable` when
  that tip cannot be read, as a reverse `start` already did.
- `examples/rgb-regtest` pins rgb-lib to kaleidoswap/rgb-lib `4f6d77e`
  (rgb-lib 0.3.0-beta.8 on the fork, RGB 0.11.2-rc.3) and rgb-consensus to
  `=0.11.2-rc.3`, and passes the `ReceiveAmountPolicy` its receives now
  take. The rgb-regtest workflow's default maker moves to `1b31d2a`, which
  carries the same rgb-lib: beta.8 migrates the wallet database, which an
  older maker refuses to open.
- The rgb-regtest example's `Cargo.lock` records the SDK at 0.19.0, so the
  workflow's `--locked` build accepts this release.

### Added

- L-USDT claims without L-BTC. `CreateReverseRequest.claim_fee_output` and
  `CreateChainRequest.claim_fee_output` (`claimFeeOutput`) ask the maker's
  L-USDT lockup to also pay L-BTC to the same HTLC; the response's
  `claim_fee_output` (`ClaimFeeOutput { asset_id, amount }`, under
  `claim_details` on chain swaps) says whether it does. Check it with
  `ClaimFeeOutput::validated_amount`. Claim such a lockup with
  `SwapScript::construct_liquid_fee_output_claim` /
  `constructLiquidFeeOutputClaim` (or `LiquidFeeOutputClaim` directly): a
  script-path claim of both HTLC outputs that pays the full L-USDT amount to
  the payout address and the whole L-BTC output as the fee, with no wallet
  input. Without `claim_fee_output` in the response, claim with
  `prepare_liquid_claim` as before.
- Liquid-to-Liquid L-USDT chain swaps: `create_chain_swap` /
  `createChainSwap` accept `L-BTC -> L-USDT` and `L-USDT -> L-BTC`. The
  L-USDT side is trusted the same way as `BTC -> L-USDT`: the caller's
  `lusdt_asset_id` pin (testnet, regtest) or the canonical USDt (mainnet),
  cross-checked against the chain card's `toAssetId` (`L-BTC -> L-USDT`) or
  `fromAssetId` (`L-USDT -> L-BTC`). The L-USDT leg is spent through a
  caller-funded PSET (`prepare_liquid_claim` / `prepare_liquid_refund`), the
  L-BTC leg by `construct_claim` / `construct_refund`. Other L-USDT chain
  routes stay refused.
- `GetChainPairsResponse::get_lbtc_to_lusdt_pair` and
  `get_lusdt_to_lbtc_pair`.
- Receiving an exact amount. `CreateReverseRequest.onchain_amount`
  (`onchainAmount`) asks the maker to lock exactly that amount instead of
  invoicing a fixed `invoice_amount`; set one of the two.
  Since the maker then picks the invoice, `onchainAmount` requires the
  accepted pair card (`pair_hash`), and
  `CreateReverseResponse::validate_amounts` requires `onchainAmount` in the
  response to equal it, the invoice to carry an amount, and that amount to be
  at most what the card asks for that payout. The UniFFI `CreateReverseRequest.invoice_amount` becomes optional
  to make room for it. New `CreateReverseResponse::invoice_amount_sat`.
- `post_quote` / `postQuote` for the KaleidoSwap maker's `POST /v2/quote`,
  with either side fixed: `MakerQuoteRequest::from_amount` (what you send) or
  `MakerQuoteRequest::to_amount` (what you receive). The answer is checked
  for the fixed amount, the pair and a breakdown that adds up
  (`MakerQuoteResponse::validate`).
- High level: a reverse quote that fixes `Amount::Receive` sets
  `QuoteBinding.exact_receive`, and `start` creates the swap with
  `onchainAmount` so the destination receives exactly the quoted
  `to_amount`; it refuses an invoice above the quoted `from_amount`. This
  needs a maker that accepts `onchainAmount` on reverse creates.
- Upstream boltz-rust `dcec049`: `BtcSwapTx::new_claim_confirmed` builds a
  Bitcoin claim from a confirmed lockup only, taking the confirmed output
  that carries the swap's exact amount, and errors (for the caller to
  retry) until the chain client sees one. Backed by the new
  `BitcoinClient::get_confirmed_address_utxos`, which has a default body
  that returns an error.
- `CreateReverseResponse::validate_magic_routing_hint` checks that the
  invoice's magic routing hint carries our claim key.
- Timeout bounds against the current tip:
  `CreateSubmarineResponse::validate_timeout`,
  `CreateReverseResponse::validate_timeout` and
  `CreateChainResponse::validate_timeouts`. A lockup the counterparty funds
  must leave at least six hours to claim; a lockup the user funds must be
  refundable within fourteen days and not already.

### Added — TypeScript swaps in one call

The npm package adds the following high-level methods.

- `kaleido.swap({ from, to, fromAmount | toAmount | invoice, destination,
  refundAddress })` quotes and starts in one call. A refusal rejects with a
  `SwapError` (`PAIR_UNAVAILABLE`, `AMOUNT_OUT_OF_LIMITS` or
  `MAKER_REJECTED`). `swap(id)` still looks a swap up.
- `kaleido.swap(quote, options)` starts what `quote` priced: `start`, taking
  the answer as returned, so a refusal rejects there with the same codes.
- `quote` also takes `{ from, to }` with exactly one of `fromAmount`,
  `toAmount` or `invoice`, the words a `Quote` answers with.
- `Swap` gains `deposit` (`{ kind: "lightning", invoice }` or
  `{ kind: "onchain", address, amount, uri? }`), `status` and `updates()`
  (six states, see `statusOf`), and `completed()`.
- `createKaleidoSwap` takes `mnemonic` in place of `signer`, and on the Node
  entry a directory path as `store`.

### Fixed

- `examples/rgb-regtest` reports name the rgb-lib commit the bridge was
  built with, read from its `Cargo.lock` at build time, instead of a
  hand-kept one that had fallen behind the pin; the native run takes the
  maker commit from `RGB_MAKER_REVISION`, which both runs now require.

### Changed — dependencies

- `Cargo.lock` moves to tokio 1.54.1 and rustix 1.1.6, which clear
  RUSTSEC-2026-0386 and RUSTSEC-2026-0486. The Python wheels and the React
  Native libraries are built from this lockfile. Lockfile only; no manifest
  changes.

### Changed — documentation

- `docs/rgb-swaps.md` is the guide to USDT-RGB submarine and reverse swaps. It
  replaces the design plans in `docs/`. `docs/compatibility.md` and the route
  fixture cover the maker's public routes only.

## [0.18.0] - 2026-12-02

### BREAKING — USDT-RGB lock consignments move over the maker API

RGB proxy protocol 1.0 (rgb-lib 0.11.2) has no lookup by recipient id, so the
maker (kaleidoswap-maker-rs#1074) stopped exchanging HTLC lock consignments
through a proxy and dropped `transportEndpoints` from the `rgb` object of a
create response.

- `RgbLock.transport_endpoints` and `RgbHtlcContext.transport_endpoints` are
  removed, with the check that every endpoint was `rpc://` or `rpcs://`. A
  `transportEndpoints` from an older maker is ignored.
- Added `RgbLockConsignment` (`consignment`, base64; `txid`; `vout`) and two
  client methods, both authenticated with the swap's `swapAuth`:
  - `post_submarine_rgb_lock` / `postSubmarineRgbLock`: a submarine taker
    locks with rgb-lib's `send` and no transport endpoint, then hands the
    consignment to `POST /v2/swap/submarine/{id}/rgb-lock`. Posting again
    replaces a consignment rgb-lib refused, until the pay deadline.
  - `get_reverse_rgb_lock` / `getReverseRgbLock`: a reverse taker reads the
    maker's consignment from `GET /v2/swap/reverse/{id}/rgb-lock` and accepts
    it with rgb-lib's `accept_htlc_consignment`.
- `examples/rgb-regtest` pins rgb-lib to kaleidoswap/rgb-lib `3eb09ae`
  (`ks/dev`, the fork merged onto upstream master, 0.11.2-rc.2) and uses the two routes.

## [0.17.0] - 2026-11-23

### One name on every registry: `kaleidoswap`

The SDK is published as `kaleidoswap` on npm, PyPI and (by git tag) Cargo,
and its React Native package as `kaleidoswap-react-native`.

| | Up to 0.16.0 | From this release |
| --- | --- | --- |
| npm | `@kaleidorg/swap-sdk` | `kaleidoswap` |
| npm (React Native) | `@kaleidorg/swap-sdk-react-native` | `kaleidoswap-react-native` |
| PyPI | `kaleidorg-swap-sdk` | `kaleidoswap` |
| Python import | `kaleidorg_swap_sdk` | `kaleidoswap` |
| Rust crate and import | `kaleidorg-swap-sdk` / `kaleidorg_swap_sdk` | `kaleidoswap` |

The rename itself changes only names; the API changes in this release are
listed below. To migrate, swap the dependency and replace the old name in
imports (`@kaleidorg/swap-sdk/arkade` becomes `kaleidoswap/arkade`). The old
packages stay published and are deprecated in favour of the new ones.

The React Native package's optional `./arkade` entry still re-exports
`@kaleidorg/swap-sdk/arkade` below 0.14, the last line built on
`@arkade-os/sdk` 0.4.

### Added — `apiKey` on `kaleidoswapHttpTransport`

The Arkade corridor transport takes the partner's `kld_` key as `apiKey` and
sends it as `Authorization: Bearer …` on every corridor request to the maker's
origin, so swaps created through the Arkade venue are attributed like those
created on the `/v2` routes.

### BREAKING — Removed: the organisation-key client

Swaps are attributed with the organisation's `kld_` key alone. The
organisation-key client and everything that sent `X-Kaleido-Org-Key` are
gone:

- Rust: `kaleido::OrgKey`, `kaleido::ORG_KEY_HEADER`, `KaleidoOrgClient`,
  `KaleidoOrgClientOptions`, `BoltzApiClientV2::org_key` and
  `MakerAttribution::OrgKey` (an `org_key` answer now reads as
  `MakerAttribution::Other`). `kaleido::ATTRIBUTION_HEADER` stays.
- Python: `SwapClient.kaleido_org` and `SwapClient.org_key`.
- WASM/TS: `SwapClient.forKaleidoOrg`, the `orgKey` getter,
  `createKaleidoOrgClient`, `KaleidoOrgClientOptions`, `ORG_KEY_HEADER` and
  `normalizeOrgKey`, plus the `orgKey` option on `PayThroughClient` and
  `kaleidoswapHttpTransport`. `ATTRIBUTION_HEADER` is still exported, now
  from the partner-key module, and `MakerAttribution` drops `"org_key"`.
- WASM/TS: the `allowBrowser` option on `forKaleidoMaker` and
  `createKaleidoMakerClient`. Every key Platform issues builds in a page, a
  worker and an extension already, so the override had nothing left to allow;
  passing it is now an unknown-option error.

To keep attributing swaps, build the client from the `kld_` key instead:
`KaleidoMakerClient` in Rust, `SwapClient.kaleido_maker` in Python,
`createKaleidoMakerClient` in TypeScript, or the `apiKey` option on
`PayThroughClient`.

### BREAKING — Rust core: `elements` 0.27 and `secp256k1` 0.33, merged from upstream boltz-rust

This merges `SatoshiPortal/boltz-rust` trunk as of 2026-11-17 (previous merge
point `7542d2e`). Only the Rust crate's dependency surface changes; the
TypeScript, Python and React Native APIs are unchanged.

- `elements` moves from 0.26 to 0.27. Rust callers that build or inspect
  `elements` types the SDK hands out (transactions, witnesses, proofs) move to
  0.27 with it.
- The MuSig2 dependency moves from a git pin of the yanked
  `secp256k1` 0.32.0-beta.2 to `secp256k1` 0.33.1 from crates.io, so a fresh
  dependency resolution no longer needs a git source. Nonces are generated
  with the 0.33 API from OS randomness, the signing key and fresh extra
  randomness.
- `electrum-client` moves to 0.25.2.
- The crate root re-exports `elements::hex::DisplayHex` in place of
  `elements::hex::ToHex`, which `elements` 0.27 no longer has. Call
  `to_lower_hex_string()` where you called `to_hex()`.
- The toolchain is pinned to Rust 1.100 in `rust-toolchain.toml` and CI.

### Changed — claims and refunds read their lockup from the chain client

- A claim takes its lockup UTXO only from the caller's chain client. When the
  client errors or does not see the lockup yet, building the claim fails and
  can be retried; it no longer falls back to the maker's copy of the lockup
  transaction. Wallets that claim as soon as the maker reports the lockup
  should expect, and retry, this error while their indexer catches up.
- A refund that falls back to the maker's copy of the lockup transaction uses
  it only once the chain client returns that transaction by its txid, and
  reads the refunded output from the chain client's copy.
- `BtcSwapTx::new_refund_with_utxo` and `LiquidSwapTx::new_refund_with_utxo`
  are new, and `BtcSwapTx::new_claim_with_utxo` and
  `LiquidSwapTx::new_claim_with_utxo` are now public: they build a claim or
  refund from a caller-provided lockup UTXO with no maker API call. They apply
  the same UTXO checks as `new_claim` and `new_refund`: the UTXO must pay the
  swap script (in the swap asset on Liquid), with exactly the expected amount
  for a claim and a positive amount for a refund. RGB HTLCs and L-USDT swaps
  keep their dedicated flows and are refused here.

### Changed — dependencies

- `Cargo.lock` moves to url 2.5.9 and form_urlencoded 1.2.3. Lockfile only; no
  manifest changes.

## [0.16.0] - 2026-11-20

### The `kld_` partner key is public, and carries the partner fee

A partner's `kld_<env>_<key_id>_<secret>` key is now a public partner
identifier: ship it in the app as a build constant. It attributes swaps and
carries the partner's fee, and never a lower price or higher limits. The SDK
sends it on pricing and creation and exposes the partner fee line.

- The `kld_` client runs everywhere: `createKaleidoMakerClient` /
  `BoltzClient.forKaleidoMaker` in a page, a Web, shared or service worker
  and a browser extension, `SwapClient.kaleidoMaker` in React Native without
  `{ allowMobile: true }`, and `PayThroughClient({ apiKey })` outside a server
  runtime. `allowBrowser` and `allowMobile` are still accepted and only apply
  to a future secret, server-only key kind (`ApiKeyKind::Secret`, which
  Platform does not issue). New: `ApiKey::kind()` and
  `KaleidoMakerClient::api_key_kind()`, both `ApiKeyKind::Public` for every key.
- The key goes on every request to the configured maker and nowhere else,
  the pair cards included, so amounts and `pairHash` come from the keyed card.
  `KaleidoSwap` takes it as `api_key` (Rust, Python, React Native) / `apiKey`
  (TypeScript), and prices its quotes from the keyed card.
- Pay-through accepts the same partner key format as the Rust client.
- The partner fee line: pair cards' fees carry `partner_percentage` /
  `partnerPercentage` (the partner's part of `percentage`, which already
  includes it; `SubmarineFees`, `ReverseFees` and `ChainFees` gain
  `partner()`), `KaleidoSwap` quotes carry `fees.partner` (`from − to =
  maker + partner + miner`; the partner line is floored as the maker charges
  it, and the maker's line rounds exactly as it does without a key), and pay-through creates carry `fees.partner`
  (`0` when the maker omits it). The partner fee comes only from the key;
  there is no per-request fee option.
- The `X-Kaleido-Attribution` answer is returned as data, not only logged:
  `last_attribution()` on the Rust client (`MakerAttribution`), the UniFFI
  `SwapClient` and `KaleidoSwap`; `lastAttribution` on the TypeScript
  `SwapClient`, `KaleidoSwap` and `PayThroughClient`; and `attribution` on a
  pay-through create. `"none"` means the maker did not recognise the key and
  answered with the public price, unattributed. A keyed create answered with
  anything but `api_key` also logs a warning. TypeScript adds
  `MakerAttribution` and `readAttribution`.
- Breaking for Rust struct literals only: `SubmarineFees`, `ReverseFees`,
  `ChainFees`, `kaleidoswap::Fees` and `KaleidoSwapOptions` gain a field.

### Deprecated — organization keys

`KaleidoOrgClient` and `KaleidoOrgClientOptions` (Rust), `SwapClient.kaleido_org`
(Python, React Native), `createKaleidoOrgClient`, `BoltzClient.forKaleidoOrg`,
`KaleidoOrgClientOptions`, `ORG_KEY_HEADER`, `normalizeOrgKey` and the `orgKey`
options of `PayThroughClient` and `kaleidoswapHttpTransport` (TypeScript) are
deprecated. Use the public `kld_` key, which also carries the partner fee.
Nothing is removed in this release.

### Fixed

- Chain and reverse payout floors charge the pair card's fee on the converted
  payout, `floor(amount × rate) − fees.total(that amount)`. The percentage is
  no longer taken on the lock amount and subtracted in claim units, so a
  BTC → L-USDT chain create whose claim matches the card is accepted.
  Same-asset cards (`rate` 1) are unchanged. The funding ceiling is the one
  shipped in 0.14.2.
- A pair card whose fees take the whole payout (a percentage of 100 or more,
  or miner fees that saturate) is refused instead of flooring the payout at
  zero, which would have accepted any claim amount. Fee totals saturate
  rather than overflow.
- Chain and reverse swaps recognize `transaction.refunded.confirmed`. The
  maker emits that, and `transaction.refunded`, when it reclaims its own
  lockup; `transaction.refunded.mempool` is not emitted and is accepted the
  same way. `canRefund` treats them as a cooperative refund of the taker's
  chain lockup while that lockup is still unspent. An unknown status stays
  unknown.

### Changed — dependencies

- `Cargo.lock` moves to quinn-proto 0.11.19, quinn-udp 0.5.16, rustls 0.23.46,
  rustls-webpki 0.103.17, webpki-roots 1.0.12, zstd-sys 2.1.3 and
  electrum-client 0.25.2. Lockfile only; no manifest changes.

### Changed — documentation

- `docs/releasing.md` gains a "Security releases" section: a fix is reviewed
  and tested in a private mirror that publishes nothing, then released from
  this repository as usual. `SECURITY.md` summarizes it under "How Fixes
  Ship".

## [0.15.0] - 2026-11-17

### BREAKING — the arkade venue moves to `@arkade-os/sdk` 0.5 + `@arkade-os/swap` 0.1

The peer ranges become `@arkade-os/sdk >=0.5.0 <0.6.0` and
`@arkade-os/swap >=0.1.0 <0.2.0`. The venue's public surface —
`ArkadeIntentsVenue`, `ArkadeSwapRecord`, the flows seam, the serialized
covenant options — is unchanged, so consumers move on the peer ranges
alone.

- The corridor-era RFQ surface (`RfqSwapManager`, the flows, the wire
  builders, `httpTransport`) ships as the 0.1 line's `protocol`
  subpath, written against the 0.5 wallet API: the port re-points the
  venue's machinery there. The maker-compatible HTTP corridor keeps
  working unmodified.
- Flows lost their `arkServerUrl` argument (the server rides the
  wallet); `createOffer`/`cancelOffer` lost theirs.
- `pushClaim`/`pushRefundWithoutReceiver` take the covenant as
  `contract` and return `{txid, spent}`/`{txid, left}`; the venue maps
  both onto its own stable `{arkTxid}` record shape and passes `spent`
  through so piecemeal funding stays claimable.
- `RfqSwapManager` is deprecated upstream in favour of
  `createSwapClient`; this port is the maker-compatible stepping
  stone, and the SwapClient move is tracked as the next chapter
  (kaleidoswap/swap-sdk#181).

### BREAKING — `SwapSigner` signs instead of handing out a keypair

`KaleidoSwap` no longer asks the signer for a secret key, so a signer can keep
its keys in a hardware wallet, a secure enclave or a remote service.

- `SwapSigner` (Rust, Python, React Native, TypeScript) replaces `derive_key`
  with `public_key(index)`, `sign_schnorr(index, sighash)` for the script-path
  claim and refund, and `musig_nonce(index, session)` /
  `musig_partial_sign(index, session, our_nonce, their_nonce)` for the
  cooperative MuSig2 key path. `derive_preimage` stays. The secret MuSig2 nonce
  never leaves the signer: it is generated by `musig_nonce`, kept, and spent
  on one partial signature. **Breaking** for every caller that implements
  `SwapSigner`; `MnemonicSigner` / `mnemonicSigner` keep working unchanged.
- Signatures returned by a signer are checked before they go into a
  transaction: a script-path signature against the swap key, a partial
  signature against the session.
- A MuSig2 nonce from `MusigNonces` (behind `MnemonicSigner`) signs only for
  the key and session it was generated for; any other call is an error that
  leaves the nonce in place.
- A signer error keeps its own code (`Error::Signer` in the core), and a
  claim or refund the signer could not sign is retried on the next tick
  instead of failing the swap.
- Rust: the claim and refund builders take a `SpendSigner`
  (`SwapScript::construct_claim_with_signer`,
  `construct_refund_with_signer`, `sign_claim_with`, `sign_refund_with` on the
  Bitcoin and Liquid transactions). The `Keypair` entry points stay and
  delegate to `KeypairSigner`. `SwapFlows::verify_lockup`, `sign_claim` and
  `sign_refund` take a public key or a `SpendSigner` instead of a `Keypair`.
- TypeScript: the wasm package adds `WasmMnemonicSigner`, behind
  `mnemonicSigner`, and exports the `MusigSession` type.

### Fixed

- `KaleidoSwap`: a submarine refund takes the script path only once the
  lockup's timelock has matured. Before that, a failed cooperative refund is
  retried on the next tick instead of saving a script-path refund that cannot
  confirm yet, and `watch` keeps following the swap.
- The swap status response (`get_swap`, and the TypeScript pay-through
  `status`) accepts `failureDetails` as a JSON object as well as a string.
  An object is returned as its JSON text, so the field's type is unchanged.
- Esplora `get_output_status` (Bitcoin and Liquid) reads transaction presence
  from `/tx/{txid}`, so it returns `None` for a transaction the server has not
  seen, as documented, and errors on an output index the transaction does not
  have.

### Added

- The regtest suite runs a `KaleidoSwap` submarine swap whose Lightning
  payment fails through `refundable`, `refunding` and `refunded`, followed
  both by `watch` in the process that funded it and by `resume` in a new
  instance over the same store, and checks the refund is confirmed on chain.

### Changed

- `KaleidoSwap`: a reverse swap's preimage mixes 32 random bytes, drawn by
  `start` and kept on the record as `preimageSalt`, into the signer's
  preimage for the swap's index. Records written before keep the signer's
  preimage as is. `SwapSigner` and the store interface are unchanged.

- `KaleidoSwap` prices its claims and refunds from the chain client's
  `/fee-estimates` instead of a flat 2 sat/vB. The new `fee_policy` option
  (`feePolicy` in TypeScript) sets the confirmation target (default 2
  blocks), a floor and a ceiling per chain (Bitcoin 1 and 500 sat/vB, Liquid
  0.1 and 1), and `max_fee_percent` (default 10): a spend whose fee would
  exceed that share of the lockup is not signed and fails with the new
  `FEE_TOO_HIGH` code, before a claim hands out the preimage, and is retried
  on the next poll. An estimate that cannot be read signs nothing and fails
  with `CHAIN_UNREACHABLE`; an empty one gives the floor. The cap prices a
  spend at the larger of the sizes it can have, covering the script path.
  A claim already under way is always signed: at no less than the rate its
  first attempt was signed at, which is kept in the record, and under 50% of
  the lockup (or `max_fee_percent` if higher). `fee_sat_per_vb` now fixes the
  rate and skips the estimate; it is raised to the chain's floor, and a rate
  below both floors is refused. Fee options that cannot be used are refused
  by the constructor with `INVALID_AMOUNT`.
- Breaking for Rust callers of the seams: `SwapFlows` gains
  `fee_estimates`, `sign_claim` and `sign_refund` take the fee rate,
  `DefaultFlows::new` no longer takes one, and `KaleidoSwap::with_seams`
  returns a `Result`. `EsploraBitcoinClient` and `EsploraLiquidClient` gain
  `fee_estimates`.

## [0.14.2] - 2026-11-10

A patch release with one fix on top of 0.14.1.

### Fixed

- The amount to lock that a submarine or chain swap is checked against now
  converts the pair card's fees together with the payout, since they are in
  the payout's units, and charges the fee percentage on the gross amount.
  Submarine swaps that fund an asset (such as USDT-RGB or L-USDT to
  Lightning) no longer reject the maker's quote, and on chain swaps the bound
  is in the lockup's units. A bound that would reach `u64::MAX` is an error.

## [0.14.1] - 2026-11-09

A patch release for the `KaleidoSwap` high-level layer: reverse-swap claims
follow the chain once started, and store indexes are taken exclusively.
Recommended for every 0.14.0 user; see the security advisory
GHSA-27v4-cvw8-64rf.

### Changed

- `KaleidoSwap`: once a reverse swap's claim is started, it is followed on
  chain until it confirms or something else spends the lockup, whatever the
  maker reports and also while the maker cannot be reached. A reverse swap is
  `settled` when its own claim confirms. The maker reporting the payment taken
  claims a lockup that is still unspent.
- A claim falls back to the script path on any failure of the cooperative
  claim.
- `FileStore` (Rust and TypeScript) hands out an index by creating a
  `taken-<n>` marker exclusively, so instances and processes sharing a
  directory never get the same index, and a counter that went back is
  skipped past. `start` also skips any index a record in the store already
  uses.
- The store rules in each README add: keep the store directory out of device
  and cloud backups.

## [0.14.0] - 2026-11-08

This release adds `KaleidoSwap`, a high-level surface in the Rust core with
Python, React Native and TypeScript bindings: `quote`, `start` and `resume`
over the Boltz `/v2` routes the maker serves, with one phase machine, injected
keys and persistence, and checks on the maker's answers before anything is
persisted. The swap engine gains the matching create-time checks against the
accepted pair card and the configured Lightning network, which are breaking
for `RfqQuote::verify_receive_invoice` and `PayThroughClient` callers. Every
binding documents the high-level API and ships `simple/` and `advanced/`
examples.

### Added — `kaleidoswap`, a high-level surface in the Rust core, with Python, React Native and TypeScript bindings

One verb per step — `quote`, `start`, `resume` — for the routes the maker
serves over Boltz `/v2`: Lightning to on-chain BTC or L-BTC (reverse) and
on-chain BTC or L-BTC to Lightning (submarine). A quote names both sides,
`pay` and `receive`, each an `Asset`: what it is and where it lives
(`lightning:BTC`, `liquid:BTC`, `bitcoin:rgb:<contract>`, `spark:<token>`), so a
destination on the wrong layer or network is refused locally, and the protocol
follows from the two sides instead of being inferred. Its `amount` says what
it fixes: `Pay`, `Receive`, or the `Invoice` a swap to Lightning pays. `quote` answers with a `Quote` or a `Refusal`
value; `start` creates the swap, verifies the lockup against the caller's own
key and persists the record, including `swap_auth`, before it returns, and
never moves funds. Before persisting, it checks the maker's response against
the quote: the hashlock and invoice against the swap's own preimage, the
invoice amount against the request, the payout and the lockup amount against
the quoted terms, and that the pair terms are still the ones quoted. A reverse
swap's invoice is handed out only when its lockup timeout leaves room to
confirm and claim (12 blocks on Bitcoin, 120 on Liquid, twice the claim
safety margin), measured against the configured chain client rather than the
maker; otherwise `start` fails with `SWAP_EXPIRED`, or `CHAIN_UNREACHABLE` when
the tip cannot be read. A `Swap` follows one phase machine over every protocol
(`awaiting_funding → funded → locked → claiming → settled`, with
`refundable → refunding → refunded` and `failed`), claims or refunds on its
own as the maker's status moves, and reports every failure as a `SwapError`
with a code.

The phase machine, the pricing and every check live in the Rust core
(`kaleidorg_swap_sdk::kaleidoswap`), so each binding inherits the same one.
Keys and persistence are injected: a `SwapSigner` (`MnemonicSigner` wraps
`SwapMasterKey`) and a `SwapStore` that also owns the BIP85 index counter. The
application implements both — foreign traits in Python and React Native, plain
objects in TypeScript — and records cross the store as JSON. The
`SwapRecord` the bindings return carries the fields worth showing and not the
whole document, so the maker's credential reaches a store only through
`SwapStore.put`. `MemoryStore`
ships everywhere; `FileStore` keeps one JSON file per swap, owner-readable
only, refuses ids that are not plain tokens, and never hands out an index
twice. `resume()` makes one pass over the store at startup and reports what it
settled, refunded, failed or is still following, and lists any swap it could not
move with its error — one such swap never stops the others from being resumed.
Every request to the maker has a timeout (30 s by default, `maker_timeout`), and
a refund falls back to the script path when the maker will not co-sign.
A refund this layer broadcast ends the swap as `refunded` once the chain client
sees it confirmed, since a submarine maker reports no refund status of its own.
An expired or failed submarine swap is `refundable` when an unspent output pays
its lockup address, read from the chain client rather than from whether a status
poll saw the funding; an unreadable chain leaves the swap in flight. `watch` and
`settled` keep polling through a maker or chain they cannot reach and keep
retrying a refund that cannot be spent yet, and end on any other error.

Chain swaps, L-USDT, RGB, the Arkade corridor, Spark and pay-through are not
routed by this layer yet and come back as a `pair_unavailable` refusal that
names where each one lives. The default Liquid testnet Esplora for this layer is `liquid.network`,
which does not rate-limit UTXO lookups. Status is polled. `BoltzApiClientV2`
gains `base_url()`, and `Error` in the Python and React Native bindings gains a
`Swap` variant carrying the code. Three examples under
`typescript-sdk/examples/simple/` mirror `advanced/02-submarine.ts` and
`advanced/03-reverse.ts` in a fraction of the lines, plus a `resume.ts`; the
same three are in `packages/react-native/examples/simple/`. `resume.ts` exits
non-zero when a swap ends anywhere but `settled`, and the submarine and reverse
examples stop when `resume()` could not move a swap.

`start` parses the destination and the refund address, and checks them against
the configured network, before it contacts the maker. `watch` and `settled`
keep retrying a refund only while the failure is one waiting can fix, and end
on one that will fail the same way again.

`Swap::action()` reports the zero-conf limit from the maker's pair terms when
`start` created the swap, when the maker accepts unconfirmed funding; `start`
refuses pair terms the maker no longer publishes. It offers the maker's BIP21
URI as `bip21` only when it names exactly the verified lockup address and
amount, with an `assetid`, if any, of L-BTC on Liquid, and no repeated
parameter or any other parameter, such as `lightning`, that a wallet could act
on instead.

A swap to Lightning checks the invoice's own expiry by the local clock: `quote`
and `start` refuse, with the new `INVOICE_EXPIRED` code and before the maker is
contacted, an invoice with less than `MIN_INVOICE_VALIDITY` (10 minutes) left,
and a quote priced against an invoice expires no later than that.

Every `Swap` handle one `KaleidoSwap` gives out on the same id — from `start`,
`swap` or `resume` — shares a lock: `tick` and `refund` wait for any other in
flight on that swap and reload the record from the store before acting, so two
handles never both claim or both refund.

A claim or refund is saved to the record, signed, before it is broadcast, and
its txid is recorded once the chain has it, as `GET /tx/:txid` reports it. A
tick or `refund()` that finds one saved rebroadcasts it, or records it when the
chain already has it, instead of signing a second spend of the lockup. A saved
transaction is kept through every failed broadcast except an answer that its
inputs are missing or spent; then the lockup's spender is looked up, and a spend
paying the swap is recorded as its claim or refund, any other spend ends the
attempt, and no spend leaves the next attempt to sign afresh. A swap that ends
settled or refunded drops anything saved, and `refund()` on an ended swap
broadcasts nothing. `SwapFlows` splits `claim` and `refund` into `sign_claim`
and `sign_refund`, which return a `SignedTx`, plus `broadcast`, `tx_seen` and
`lockup_spender`, and `DefaultFlows::new` takes the two Esplora clients.

`watch` and `settled` also keep polling through a store they cannot read and a
failed claim broadcast while the lockup is more than the claim safety margin
from its timeout. A broadcast refused with a 4xx answer is no longer retried as
transient, unless it names a timelock that is not yet final.

The headroom a reverse swap's lockup timeout must leave for `start` to hand
out the invoice can be set per chain with `reverse_timeout_headroom`
(`reverseTimeoutHeadroom: { bitcoinBlocks?, liquidBlocks? }` in TypeScript) in
every binding. Each chain defaults to 12 and 120 blocks as before, and a value
below one and a half times the claim safety margin (9 and 90) is raised to it.

### Added — the high-level surface documented in each binding

The Python, TypeScript and React Native READMEs document `KaleidoSwap` in each
binding's own syntax: constructing it with a store and a signer, `resume()` and
following the swaps it reports, `quote` with the `Asset` values and which
`Amount` kind prices which route, handling a refusal, `start`, the swap's
action, following it to the end, and the phases. Each states the store rules:
a store belongs to one swap mnemonic, one `FileStore` and one `KaleidoSwap`
per directory per process, no resetting or restoring a store from an older
backup while its mnemonic is in use, and a new swap mnemonic when a store is
lost; and what a store of your own guarantees for `put` and `nextIndex`. The
React Native README notes that a JavaScript `SwapStore`, `SwapSigner` or phase
listener is a foreign-trait callback that has not been run on a device yet.

The React Native examples build one `KaleidoSwap` at app scope and share it,
and `resume` follows every swap still in flight before reporting the ones it
could not move. `npm run typecheck:examples` in `packages/react-native`
type-checks them against the generated module, and the React Native build in
CI runs it.

### Changed

- The atomic pair constants use the maker's canonical pair ids
  (`BTC@L1/USDT-RGB@L1`, `USDT-RGB@L1/BTC@L1`).
- The examples of every binding are split into `simple/`, on the high-level
  `KaleidoSwap` surface, and `advanced/`, on the swap engine, each with a
  submarine and a reverse swap. TypeScript's `examples/easy/` is now
  `examples/simple/` and the numbered examples are under `examples/advanced/`;
  `npm run typecheck` in `typescript-sdk/examples` now checks both folders. The
  Python examples move to `bindings/python/examples/advanced/` beside new
  `simple/submarine.py` and `simple/reverse.py`. The Rust examples move to
  `examples/advanced/` under their existing `cargo run --example` names, beside
  new `simple_submarine`, `simple_reverse`, `advanced_submarine` and
  `advanced_reverse`. Each folder keeps its swap state in its own gitignored
  `swaps/` subdirectory.
- The TypeScript live suite authenticates to ldk-server with macaroons. Its
  helper takes the node's hex `admin.macaroon` in
  `KALEIDO_LIVE_LDK_MACAROON`, which replaces `KALEIDO_LIVE_LDK_API_KEY`, and
  sends each call a copy bound to that call's method, body and time, as
  current ldk-server requires. `npm test` checks the binding against
  ldk-server's reference vector.
- Create calls that pass a `pairHash` now check the maker's response against the
  pair card behind that hash: the reverse payout, the chain computed leg and the
  submarine `expectedAmount` stay within what the card's rate and fees imply. A
  card the maker has since replaced is refused. A caller-supplied reverse
  invoice is checked the same way.
- Submarine create responses check a non-empty `bip21` against the response's
  address, amount and asset; a response that names no `assetId` funds L-BTC,
  so its `bip21` may carry a Liquid network's L-BTC asset id.
- `RfqQuote::verify_receive_invoice` takes the Lightning network the client pays
  on and refuses an invoice for another one. **Breaking** for Rust callers.
- `PayThroughClient` takes a required `lightningNetwork` option and refuses an
  invoice for another network. **Breaking** for TypeScript callers.
- The generated Python `__str__` output prints `swap_auth` and `blinding_key` as
  `<redacted>`; the attributes stay readable.

## [0.13.0] - 2026-10-28

This release hardens the swap flows following the security review of
2026-10-28: claims ask the chain, not the maker, before revealing the preimage;
create responses are bound to the requested amounts and to a locally pinned
L-USDT asset; browser requests to the maker refuse redirects; LNURL gains a
public-only egress policy and a hardened withdraw transport; magic-routing
amounts are bounded by the invoice; and per-swap secrets are redacted from Rust
`Debug` and Python `str()`. It also aligns the SDK with maker 0.11 and makes the
React Native package load the SDK again. Rust, Python, TypeScript and React
Native packages share version **0.13.0**. It contains three breaking changes,
listed below: claims require a confirmed lockup by default, L-USDT on testnet
and regtest requires a pinned asset id, and the React Native
`SwapClient.kaleidoMaker` refuses to run in an app.

### Fixed — security integration and maker compatibility

- LNURL ignores environment proxies so DNS egress checks cannot be bypassed.
- Reverse swaps validate the invoice on the source Lightning network, including
  Signet-to-Liquid-testnet routes, independently of the destination HTLC.
- RGB claim preparation now requires a confirmed, unspent lockup with enough
  time before refund, using the same conservative default policy as other claims.
- Add the maker's optional `internalHop.payeeId` response field across bindings
  and refresh the authenticated schema to maker `823d5677` (v0.11.0 plus the
  legacy seed compatibility fix).
- React Native guidance now recommends the available public organization keys.
- The RGB regtest bridge uses the current LDK macaroon credentials, channel
  amount API and actual inbound payment IDs instead of treating hashes as IDs.


### BREAKING — React Native: `SwapClient.kaleidoMaker` refuses to run in an app

`SwapClient.kaleidoMaker(makerUrl, apiKey, timeout)` in
`@kaleidorg/swap-sdk-react-native` had no guard, so a secret `kld_` partner key
could be shipped inside a mobile app, where every user can read it. It now
throws `Exception.Generic` before the key reaches native code. An app that
builds this client on purpose must pass the new fourth argument:
`kaleidoMaker(makerUrl, apiKey, timeout, { allowMobile: true })`. This mirrors
`allowBrowser: true` on the WASM/TypeScript `forKaleidoMaker`. The recommended
fix is to create attributed swaps from a server instead. The Python binding is
unchanged. Part of phase 0 of
[kaleidoswap-maker-rs#578](https://github.com/kaleidoswap/kaleidoswap-maker-rs/issues/578).

### Fixed — React Native: the package loads the SDK again

`@kaleidorg/swap-sdk-react-native@0.11.0` loaded none of the SDK.
`import { SwapClient } from "@kaleidorg/swap-sdk-react-native"` failed. The
entry exported only `uniffiInitAsync`, and the native `installRustCrate` did
not register the module. The Android build generates the turbo module from
the `.so` it builds, and the workspace's `strip = true` had removed the ELF
symbol table that uniffi reads the components from. ubrn found no components
and rewrote `src/index.tsx`, `cpp/kaleidoswap-swap-sdk.cpp` and
`android/CMakeLists.txt` for zero modules. It runs after the iOS build, so its
output replaced the correct files. The bindings left over from iOS made the
package look complete.

`ubrn:android` now builds with `CARGO_PROFILE_RELEASE_STRIP=debuginfo`. The
Android Gradle plugin still strips the library when an app is packaged. A new
check makes `ubrn:build`, `prepack` and the tarball smoke test refuse any of
those three files when it does not load `kaleidorg_swap_sdk`. The Python wheel
and the iOS static library are unchanged.

### BREAKING — L-USDT on testnet and regtest requires a pinned asset id

The L-USDT asset a swap must carry was anchored only to the maker's pair card:
the create response was validated against asset ids the same maker served, so
a maker advertising a worthless asset as L-USDT passed every check and a
submarine or chain swap would pay real BTC for it (security review 2026-10-28,
finding 3). The asset now has to come from something the maker does not
control.

- Rust: `LiquidAssetContext::trusted_lusdt(network, pinned_asset_id)` and
  `trusted_lusdt_for_swap(...)` resolve the trusted context without I/O: the
  canonical Liquid USDt (`network::LIQUID_USDT_ASSET_ID`,
  `LiquidChain::canonical_lusdt`) on mainnet, else the caller's pin, which is
  required on testnet and regtest where USDT is issued per deployment.
  `cross_check_pair_card` then refuses a maker whose pair card advertises
  another asset; `expected_liquid_asset_context` on the pair responses is now
  that cross-check, not a trust anchor. On mainnet
  `validate_currency` also refuses an L-USDT response whose asset is not the
  canonical one whatever context the caller passed.
- UniFFI/Python: `CreateSubmarineRequest`, `CreateReverseRequest` and
  `CreateChainRequest` take `lusdt_asset_id` (optional, never sent to the
  maker). An L-USDT create on testnet or regtest without it is refused before
  any request is posted.
- WASM/TypeScript: `createSubmarineSwap`, `createReverseSwap` and
  `createChainSwap` take a trailing optional `lusdtAssetId` with the same
  rules.
- Examples: `LUSDT_ASSET_ID` pins the asset for `lusdt_submarine` and
  `lusdt_reverse`.

BTC, L-BTC and USDT-RGB swaps are unaffected.
### BREAKING — claims check the chain before revealing the preimage

`SwapScript::construct_claim` (and `prepare_liquid_claim`) now ask the chain
client, in the Rust core, for the tip height and the lockup output's status
before any cooperative request or script-path witness reveals the preimage, so
UniFFI/Python/React Native, WASM/TypeScript and direct Rust callers all inherit
the check (security review 2026-10-28, findings 1 and 2). By default a claim is
refused when the chain source has not seen the lockup, when it has fewer than
one confirmation, when a spend of it is visible in the mempool or in a block,
or when the tip is within the safety margin (6 blocks on Bitcoin, 60 on Liquid)
of the swap's refund timeout. The maker's status strings are never used for
this. Zero-conf claims, including a lockup passed to `with_lockup_tx` and
broadcast in the same call, now need an explicit opt-in. The policy lives in
`ClaimPolicy` on `TransactionOptions` (`with_min_confirmations`,
`with_allow_zero_conf`, `with_claim_safety_margin_blocks`,
`with_allow_conflicting_spend`), in the UniFFI `TransactionOptions` record
(`min_confirmations`, `allow_zero_conf`, `claim_safety_margin_blocks`,
`allow_conflicting_spend`, also on `LiquidPsetParams.options`), and in the WASM
`TxParams` / `LiquidPsetParams` (`minConfirmations`, `allowZeroConf`,
`claimSafetyMarginBlocks`, `allowConflictingSpend`). The TypeScript
`claimReverseSwap` / `claimChainSwap` helpers forward their options, and their
own snapshot checks are unchanged.

Implementors of the `BitcoinClient` / `LiquidClient` traits must add
`get_tip_height` and `get_output_status`; the Esplora and Electrum clients
implement them (`/blocks/tip/height`, `/tx/:txid/status`,
`/tx/:txid/outspend/:vout`; script history on Electrum). Bitcoin Esplora
discovery still lists unconfirmed outputs, but a claim no longer proceeds on
one.

### Added — create-time timeout headroom checks

`CreateReverseResponse::validate_timeout_headroom(current_height,
min_headroom_blocks)` and `CreateChainResponse::validate_timeout_headroom(
from_chain, from_height, to_chain, to_height, min_claim_headroom_blocks)`
refuse a response whose timeout is already mature or too close to a trusted
tip; the chain variant also requires our own lock to outlast the server's.
Exposed as `validate_reverse_timeout_headroom` / `validate_chain_timeout_headroom`
in UniFFI and `validateReverseTimeoutHeadroom` / `validateChainTimeoutHeadroom`
in WASM/TypeScript. UniFFI `ChainClient` gains `bitcoin_tip_height` and
`liquid_tip_height` so native callers have a trusted tip; TypeScript already has
`esploraTipHeight`. The reverse-swap example demonstrates both checks.

### Security

- WASM/TypeScript: browser requests to the maker no longer follow redirects.
  Native clients already refused them, but reqwest hands `fetch` no
  `redirect` mode in the browser, so a `302` from the maker was followed —
  and `fetch` strips only `Authorization` on a cross-origin hop, never a
  custom header. The per-swap `X-Swap-Auth` credential (and an organization
  key on a creation request) therefore rode along to whatever host the
  `Location` named, and the post-response guard could only report the
  disclosure afterwards. The WASM build now issues every maker request itself
  with `redirect: "error"`: the browser rejects the request at the first
  `3xx` and the credential never leaves the maker's origin. The maker API
  redirects nowhere, so a well-behaved maker sees no change; a redirecting
  one now fails the call with an error naming the refusal. Security review
  2026-10-28, finding 8.
- Create responses are bound to the amounts the caller requested. A reverse
  response's maker-generated invoice had only its payment hash checked, so a
  maker could return an invoice for ten times `invoiceAmount` and an automated
  payer paid it; a chain response's `lockupDetails.amount` and
  `claimDetails.amount` were never compared with `userLockAmount` and
  `serverLockAmount`, and the later lockup checks only enforced whatever the
  response said. New `CreateReverseResponse::validate_amounts(request, pair)`
  requires the invoice to be present, carry an amount, and equal
  `invoiceAmount` (compared in millisatoshis with checked arithmetic); new
  `CreateChainResponse::validate_amounts(request, pair)` requires exact
  equality on every leg the request fixed and non-zero legs. With the pair
  card the caller accepted, both also bound the leg the maker computed
  (`floor(amount × rate) − fees.total(amount)` as a floor on the payout, the
  inverse as a ceiling on the funding). A maker-issued invoice must now also
  be for the swap's network. Python/UniFFI `create_reverse_swap` and
  `create_chain_swap`, and WASM/TypeScript `createReverseSwap` and
  `createChainSwap`, run these checks before returning the response. Security
  review 2026-10-28, findings 4 and 5.
- Magic routing hints bound the BIP21 amount by the invoice. The maker signs
  only the address, so `check_for_mrh` now refuses a BIP21 amount of zero or
  above the invoice amount (smaller is fine: the maker deducts its fees) and
  requires an invoice with an amount. The validated destination is exposed to
  every binding as `SwapClient.check_mrh(invoice, chain)` (Python/UniFFI) and
  `BoltzClient.checkMrh(invoice, chain, network)` (WASM); the raw
  `get_mrh_bip21` / `mrhBip21` accessors stay for compatibility but return the
  maker's unvalidated response and should not be paid directly. Security
  review 2026-10-28, finding 7.
- Python: `str()` on a generated record no longer prints the maker's per-swap
  `swap_auth` credential or a Liquid `blinding_key`. `print(response)` or
  `logger.info("%s", response)` on a create response, restore detail or
  `TransactionOptions` wrote the credential — the taker's full capability over
  the swap — to application logs. The package now redacts both fields in the
  generated glue at import time (`swap_auth=<redacted>`), whichever glue the
  wheel loads; attribute access is unchanged so the value can still be
  persisted with the swap.
- Rust: `Debug` on `CreateSubmarineResponse`, `CreateReverseResponse`,
  `ChainSwapDetails`, `ClaimDetails` and `RefundDetails` redacts
  `blinding_key`, as `LiquidSwapScript` already did. The key unblinds the
  swap's confidential outputs, so a logged create or restore response gave the
  reader every amount and asset behind them.
- LNURL-withdraw (`create_withdraw_response`, `process_withdrawal`) runs over
  the same hardened transport as LNURL-pay: HTTPS on clearnet (HTTP only for
  onion services), no URL credentials or fragments, no redirects, a 30-second
  deadline per request. It previously used lnurl-rs's default client, which
  accepted plain HTTP and followed redirects while carrying the replayable
  `k1` withdrawal capability. The callback is now built by the SDK and bound
  to the validated request: it must pass the transport policy, `k1` must be
  present, the invoice must carry an amount within the advertised limits, and
  the service must answer `status: OK`.
- Every LNURL request (pay and withdraw, discovery and callback) refuses
  non-public destinations: loopback, RFC 1918, link-local, CGNAT, multicast,
  unspecified, documentation and the other reserved ranges, for IPv4 and IPv6
  including IPv4-mapped, IPv4-compatible and 6to4 addresses. Literal hosts are
  checked before any request; on native every name is resolved through a
  vetting resolver and the connection pinned to the vetted addresses, so a
  rebinding name is judged again on each connection. A server resolving an
  attacker-chosen Lightning address or voucher could otherwise be steered at
  services reachable only from its own network. `LnurlOptions
  { allow_private_hosts: true }` (`*_with_options` variants of
  `resolve_lightning_address`, `fetch_invoice`, `create_withdraw_response`,
  `process_withdrawal`) opts a development setup back in; it also permits
  plain HTTP to those private hosts, never to the clearnet.
  `blocked_ip_reason` exposes the classification. The policy is in the Rust
  core, so the UniFFI and WASM `resolveLightningAddress` inherit the default.

## [0.12.0] - 2026-10-19

This release adds a client for the maker's single-transaction atomic
BTC <-> USDT-RGB swaps, organization keys for partner attribution, pay-through
idempotency keys and typed swap DTOs, and hardens claims, Esplora broadcasts
and Arkade cancels. Rust, Python, TypeScript and React Native packages share
version **0.12.0**. It contains two breaking changes, listed below:
`forKaleidoMaker` refuses workers and extensions, and swap responses are typed
DTOs in the Rust core and TypeScript.

### BREAKING — WASM/TypeScript: `forKaleidoMaker` refuses workers and extensions

`BoltzClient.forKaleidoMaker` / `createKaleidoMakerClient` already refused a
document context, but looked for nothing else, so the attributed client built
in a Web Worker and in an MV3 extension's service worker — neither has a
`document`. It now also refuses any context exposing `WorkerGlobalScope`,
`ServiceWorkerGlobalScope` or `SharedWorkerGlobalScope`, and any browser
extension context (`chrome.runtime.id` or `browser.runtime.id`). Plain Node is
unaffected. A worker or extension that builds this client on purpose must now
pass `allowBrowser: true`, as a page already had to. Part of phase 0 of
[kaleidoswap-maker-rs#578](https://github.com/kaleidoswap/kaleidoswap-maker-rs/issues/578).

### Added — organization keys for client-side attribution

Apps, extensions and web pages can now attribute their swaps to a partner
organization without shipping a secret. They use the organization's public
x-only key, registered in the partner panel with a proof of possession
([kaleidoswap-maker-rs#578](https://github.com/kaleidoswap/kaleidoswap-maker-rs/issues/578)).

- Rust: `kaleido::OrgKey` (parse, `Display`, serde) and `KaleidoOrgClient`;
  `BoltzApiClientV2::org_key()`.
- Python: `SwapClient.kaleido_org(maker_url, org_key, timeout)` and
  `org_key()`.
- WASM/TypeScript: `BoltzClient.forKaleidoOrg({ makerUrl, orgKey, timeoutSecs })`
  and `createKaleidoOrgClient`, with no browser refusal, plus the `orgKey`
  getter. `PayThroughClient` and `kaleidoswapHttpTransport` take an `orgKey`
  option.

The key goes out in `X-Kaleido-Org-Key` on swap creation only, and only to the
configured maker. A client carries an organization key or an API key, never
both. Makers without organization-key support ignore the header and create the
swap unattributed. The SDK logs a warning when the maker reports
`X-Kaleido-Attribution` other than `org_key`.

### Added — pay-through idempotency keys

`PayThroughClient.create(request, { idempotencyKey, signal })` accepts a
caller-generated secret key and sends it in `Idempotency-Key`. Keys must be
1–128 visible ASCII characters and are validated before any request. Persist
a random UUIDv4 (or at least 128 random bits) with the payment intent before
sending, then reuse it with the same input, maker and partner attribution to
recover the original swap after a lost response or process restart.

Safe retries require maker support (companion
[maker PR #712](https://github.com/kaleidoswap/kaleidoswap-maker-rs/pull/712));
older makers may ignore the header. The SDK does not retry automatically or
generate replacement keys. `409 idempotency_in_flight` leaves the original
outcome pending or uncertain and can require operator reconciliation;
`409 idempotency_mismatch` signals changed input. A `4xx` status alone no longer
implies that no swap exists. Unkeyed creation keeps its existing behavior.
On the companion maker, preflight rejections do not consume the key and may be
retried under the same payment intent when the condition clears. After minting
has been attempted, even a later admission rejection leaves the key reserved
for reconciliation; errors are not durably cached as final rejections.

### Security

- Claims require trusted chain confirmation evidence and pin the lockup raw
  transaction/txid before revealing a preimage. Automatic claims fall back to
  the script path after cooperative failure. Matured refunds tolerate stale
  maker status. Claim safety margins and optional fee ceilings are explicit.
- Esplora broadcasts check the HTTP status and parse the returned txid. The
  Liquid client previously returned a rejected broadcast's error text as a
  successful result.
- The Arkade venue no longer cancels a `prepared` swap on a single `unknown`
  lockup read past its deadline. It waits `unknownLockupGraceSeconds`
  (default 15 minutes) so a late funding or a lagging indexer can still
  self-heal the record to `funded`.

### Added

- Stateless TypeScript eligibility and claim/refund helpers with conservative
  confirmation/CLTV checks and reuse of saved signed transactions on retries.

### Added — serde-derived TypeScript swap DTOs

Create, status and restore methods now expose public Rust-derived DTOs in Node,
browser and raw WASM declarations. Tests cover consumer compilation, exact
64-bit response integers and rejection of unsafe create amounts. Restore hashes
and detail types, payout status and payment audit payloads are preserved across
WASM and native bindings. Package CI checks declaration generation and supported
maker schema compatibility; live private-maker drift detection requires the
documented read token.

### BREAKING — Rust core and TypeScript: typed swap DTOs

Rust public struct literals for `ClaimDetails`, `RefundDetails`,
`SwapRestoreResponse`, `GetSwapResponse` and `SwapEvent` must initialize the new
optional metadata fields (`None` when absent). Adding fields to these public
exhaustive structs is a SemVer-major Rust source break. Generated Python
constructors default the new fields to `None`.

TypeScript calls previously returning `any` now expose checked DTOs. Use `1n`
with bigint response amounts/heights; assign them to `bigint`, or explicitly
range-check before converting to `number`. Request literals now reject unmodeled
extra keys (including `pairId`); use the documented request shape. The generated
`RgbLock.cooperativeRefund` is `string | undefined`, so callers requiring
`"rgb-coop-refund-v1"` must narrow/check it explicitly. `RgbLock.amount` remains
contract units (six decimals for USDT-RGB), not Bitcoin satoshis. These are
TypeScript source compatibility changes, even when the HTTP wire is unchanged.

### Added — rebuild swap scripts from recovery results

`SwapScript.fromRestored()` rebuilds BTC and L-BTC submarine, reverse and
chain-swap scripts directly from `swapRestore()` entries, with explicit side
selection for chain swaps. WASM/TypeScript and native bindings share canonical
tree/address validation and preserve amounts and Liquid blinding keys. Token
restores without the required asset context are rejected explicitly.

### Security

- LNURL-pay resolution requires HTTPS on clearnet, rejects redirects and URL
  credentials, bounds each request/body read to 30 seconds, and verifies the
  invoice description hash against LNURL metadata. Rustls/WebPKI replaces the
  OS trust store when the LNURL feature is enabled.

### Added — Lightning-address and LNURL-pay lookup in bindings

WASM/TypeScript exports `resolveLightningAddress(address, amountSat)` and native
bindings export `resolve_lightning_address`. Both use whole satoshis, reuse the
Rust LNURL resolver and require the returned invoice amount to match the request.

### Added — corridor discovery card

Rust, WASM and native clients can fetch the maker's corridor card (signature not verified) from
`GET /v1/card`; TypeScript exposes `IntentsCorridor.card()`. HTTP 404 returns
`None`/`null`, amount limits remain decimal strings, and other failures remain
errors. Only schema v0 is accepted. Raw JSON is available through
`corridor_card_raw()` / `IntentsCorridor.cardRaw()` for lossless verification;
card fetching does not verify the advertised signature.

### Added — opt-in live tests against a real maker

`npm run test:live` in `typescript-sdk` runs the TypeScript package against a
regtest KaleidoSwap maker (maker-rs's e2e stack, 0.8.0 or later). It covers:
- BTC and L-BTC submarine swaps, paid out and refunded after the timelock;
- BTC cooperative refunds with the create-time and the recovered `swapAuth`;
- L-BTC reverse claims;
- WebSocket status;
- `SwapMasterKey` restore;
- L-USDT through the caller-funded PSET path: a reverse claim, a submarine
  paid out or refunded after the timelock, and the BTC → L-USDT chain swap;
- the packed package in headless Firefox, running a whole reverse swap.

Where the maker co-signs only Bitcoin L1 lockups, the tests assert its refusal.
The suite skips unless `KALEIDO_LIVE=1`, and neither `npm test` nor CI runs it.
`test/live/README.md` has the configuration.

### Fixed — a WebSocket status stream can be stopped

`run_ws_loop` holds a handle to its own stream, so dropping the last one never
reached the shutdown it was meant to trigger: the loop kept its socket open and
kept reconnecting. In JavaScript `free()` could not stop it either, and a Node
process that had watched a swap never exited. `BoltzWsApi::shutdown` (Rust),
`SwapWsApi.close()` (TypeScript) and `SwapWsApi.shutdown()` (UniFFI) now close
the socket with a close frame and end the loop, also while it waits to
reconnect. A stopped stream stays stopped.

### Added — explicit Esplora chain-data helpers

TypeScript exports `esploraFeeEstimates(url)` and `esploraTipHeight(url)`, including
a WASM-free `./chain-data` entry. The helpers validate data, preserve fractional
sat/vB rates, honor deadlines/cancellation, and never substitute defaults after
a failed read. Document endpoint selection and the maker-backed methods' fixed
Liquid fee and unavailable-height placeholder.

### Added — transaction recovery from saved hex

`BtcLikeTransaction.fromHex(hex, "bitcoin" | "liquid")` rebuilds a saved
transaction in WASM/TypeScript without signing or broadcasting. It preserves
the transaction bytes, witnesses and txid, rejects malformed or noncanonical
encodings, and uses the existing `broadcast()` method for explicit retries.
Native bindings expose the corresponding `from_hex(hex, chain)` constructor.

### Documented — maker and upstream compatibility boundary

Record the deliberate Rust/WASM/native support matrix for upstream submarine
claim co-signing, public maker raw broadcast and BOLT12 routes. Existing Rust
compatibility methods and native submarine co-signing remain available; the
current maker does not register their exact public routes. Correct the parity
alias for WASM cooperative chain claims to native `construct_claim`, and check
the route/export policy in CI against a pinned maker router inventory.

### Added — atomic BTC <-> USDT-RGB swaps on L1

A typed client for KaleidoSwap Maker 0.8.0's `/v2/swap/atomic` routes, in the
Rust core (`kaleidorg_swap_sdk::atomic`, `BoltzApiClientV2::atomic_*`), the
UniFFI binding and the TypeScript package (`AtomicSwaps`). One transaction
moves both legs; there is no HTLC and no refund. The SDK quotes, verifies and
tracks. The wallet's rgb-lib accepts the offer, signs the proposal and accepts
the transfers; the SDK does not bundle rgb-lib.

`atomicQuote` refuses a quote that answers another pair, direction or amount,
names another asset, network or proxy than the caller expects, exceeds a fee,
slippage or offer-lifetime ceiling, or has passed its request deadline. It
also refuses a quote whose rgb-lib offer moves other amounts or another asset
than the quote, reserves another miner fee, expires at another time or adds a
platform fee: the wallet signs the offer, not the quote. An optional
`maxRgbOutputSat` caps the sats each RGB receive output carries.
Expectations are in each asset's base units: sats, or the RGB contract's
smallest unit (6 decimals for USDT-RGB), never the pair card's display units.
`maxServiceFee` bounds only the fee the maker declares. Only `minToAmount` /
`maxFromAmount` bound the price.

`atomicRequest` takes the wallet's coins (rgb-lib's `list_unspents`, which must
include the request's own inputs). It refuses a proposal for another request,
or one that lists any of the wallet's coins, or the same coin twice, as the
maker's: rgb-lib before kaleidoswap/rgb-lib#18 would sign such a coin and hand
its value to the maker. It returns the maker's inputs as `makerInputs`.
`atomicComplete` refuses a broadcast of another transaction. rgb-lib messages cross the JS and UniFFI boundaries as JSON text,
because their 64-bit seal blindings do not survive JS numbers.

The checks are pinned to a real maker: `tests/fixtures/atomic-v1` holds every
wire body of two settled regtest swaps, one per pair, captured from maker-rs's
`atomic_regtest` with real rgb-lib wallets. Rust and TypeScript replay them
byte for byte, and changed copies of the real offers are refused.

`createChainSwap` still refuses USDT-RGB: atomic swaps are not Boltz chain
swaps.

### Fixed — wait for a complete PyPI inventory after publication

Release verification retries successful PyPI metadata responses that omit
expected files, within the existing bounded retry budget. Unexpected files,
duplicate filenames and checksum mismatches still fail immediately. The
0.11.0 release exposed this race: a later registry read listed all six sealed
Python artifacts with matching hashes, allowing verification to be retried
without publishing again.

## [0.11.0] - 2026-10-12

### Fixed — React Native peer compatibility and RGB example lock selection

The React Native package accepts `@kaleidorg/swap-sdk >=0.9.0 <0.12.0`,
including the coordinated 0.11.0 release. Its Arkade peer remains `^0.0.20`
because older supported SDK versions require that version.

The native RGB regtest example fetches the reverse swap's lock transaction
through the swap-specific maker endpoint and verifies its transaction id and
HTLC output before saving the consignment and preparing the claim. It no longer
selects the first UTXO at the lockup address, which could be unrelated BTC.

### BREAKING — Rust core: RGB-aware Bitcoin swap scripts

This release adds USDT-RGB submarine and reverse swaps for KaleidoSwap Maker
0.8.0, authenticated cooperative refunds and signed credential recovery.
Rust, Python, TypeScript and React Native packages share version **0.11.0**.
RGB chain swaps remain unsupported by the SDK; the maker ships atomic-chain
pairs disabled pending production sign-off.

| Was | Now | Migration |
|---|---|---|
| Rust `Cooperative { .. }` struct literals | new optional `swap_auth` field | add `swap_auth: None` for makers without auth, or the saved credential for KaleidoSwap refunds |
| UniFFI `TransactionOptions { .. }` Rust struct literals | new optional `swap_auth` field | add `swap_auth: None` or the saved credential; Python defaults remain optional |
| `BtcSwapScript { .. }` struct literals | new public field `rgb: Option<RgbHtlcContext>` | add `rgb: None`; the constructors set it from the response |
| `Currency` had three variants | adds `Currency::UsdtRgb` (`"USDT-RGB"`, Bitcoin only) | cover it in exhaustive matches |
| `CreateSubmarineResponse` / `CreateReverseResponse` struct literals | new field `rgb: Option<RgbLock>` | add `rgb: None` |
| The Bitcoin branch of `validate_with_currency*` ignored `currency` | resolves it and refuses anything but BTC, and refuses a BTC response that carries an RGB lock | pass `None` or `Some(Currency::Btc)` for BTC swaps; validate USDT-RGB swaps with `validate_rgb` |
| UniFFI `CreateSubmarineRequest` / `CreateReverseRequest` Rust struct literals | gain optional `rgb_contract_id`; submarine also gains `rgb_max_htlc_sat` | add `None` for BTC/Liquid; pin the contract for RGB and choose the collateral cap locally; Python defaults remain optional |
| UniFFI `CreateSubmarineResponse` / `CreateReverseResponse` records | gain `rgb: Option<RgbLock>` | Kotlin, Swift and Python constructors take the new field |

### Added — RGB cooperative submarine refunds

- Explicit prepare/begin/request/complete APIs in Rust, UniFFI/Python and
  wasm/TypeScript sign the wallet-colored refund through MuSig2 before CLTV.
  They require the maker's `rgb-coop-refund-v1` capability and use the existing
  authenticated submarine `/refund` endpoint. Signing sessions are one-use;
  peer partials and the final signature are verified locally.
- Caller fee inputs must be native P2WPKH/P2TR with empty scriptSig, preserving
  the colored transaction ID through wallet finalization. This also hardens
  existing unilateral RGB spends.
- Companion maker support requires rgb-lib's read-only colored-HTLC-spend
  verifier, durable refund authorization and signing-response recovery.
  Existing script-path refunds remain available for unsupported makers.
- Rust `RgbLock` and `RgbHtlcContext` struct literals gain optional
  `cooperative_refund`; add `None` for existing fixtures/callers.

### Security — local RGB collateral and lock outpoints

- Submarine validation caps the taker's BTC collateral at 1000 sats by default.
  `validate_rgb_with_max_htlc_sat`, Python `rgb_max_htlc_sat` and the wasm create
  method's fourth argument allow a deliberate local cap. Caps are never sent to
  the maker. A successful maker claim takes all locked sats, so spend fee caps
  do not substitute for this check.
- RGB PSBT preparation requires the colored lock transaction in Rust, UniFFI
  and wasm/TypeScript. It never discovers an input from an address UTXO list,
  where a third-party uncolored output could prevent wallet coloring.

### Added — USDT-RGB submarine and reverse swaps (Rust core)

These are the client side of the KaleidoSwap maker's RGB-on-L1 HTLC routes:
`USDT-RGB → BTC` Lightning (submarine) and `BTC` Lightning `→ USDT-RGB`
(reverse). The HTLC is the standard Boltz taproot tree. It carries `htlcSat`
sats plus an RGB allocation, which the caller's RGB wallet (rgb-lib) moves.
The SDK does not depend on rgb-lib. The design follows the caller-funded
L-USDT flow; see `docs/rgb-swaps.md`.

- **`validate_rgb`** on both create responses checks the Boltz fields, then
  binds the response's `rgb` lock:
  - the contract id must be the one the caller pins (pair cards carry none);
  - the amount must be the swap amount;
  - `scriptPubkey` must be the swap address, and `recipientId` must be
    rgb-lib's canonical witness recipient id for that script on a compatible
    network. The encoder is ported and pinned by vectors from `rgb-invoicing`;
  - a reverse `htlcSat` must fund the taker's claim at `claimFeeRate`.
- **`SwapScript::prepare_rgb_claim` / `prepare_rgb_refund`** return a
  `PreparedRgbSpend`. Its template is the HTLC input, an empty `OP_RETURN` at
  output 0 and the colored payout at output 1. There are two funding modes:
  - `RgbSpendFunding::HtlcValue` pays the fee from `htlcSat`. A reverse claim
    at the advertised rate is 195 vB, exactly what the maker sizes the lock
    for;
  - `RgbSpendFunding::CallerInputs` lets the wallet add BTC inputs and change,
    accepted by `fund`.
- **`finalize_claim` / `finalize_refund`** sign the leaf only after these
  checks pass:
  - the wallet's coloring changed nothing but the 32-byte commitment;
  - rgb-lib's allocations are exactly the locked amount at output 1.

  The signature uses `Prevouts::All` at the re-derived HTLC input index.
- An uncolored spend of an RGB HTLC burns the asset, so these now refuse a
  script that carries an RGB lock:
  - `BtcSwapTx::new_claim` / `new_refund` / `sign_*`;
  - cooperative partial signing;
  - `SwapScript::construct_claim` / `construct_refund`.
- `Error::RgbFeeInputRequired` (`rgb_fee_input_required`) is returned when
  `htlcSat` cannot pay the fee and still leave a 546 sat colored output.

### Added — live USDT-RGB regtest example

- Native `examples/rgb-regtest` drives actual rgb-lib wallets, a maker daemon,
  Bitcoin Core/Esplora, an RGB proxy and two real Lightning nodes. rgb-lib stays
  outside the SDK and wasm dependency graph.
- Live validation covers submarine payment/claim, a failed-payment refund with
  a wallet BTC fee input and an early CLTV rejection, and an HTLC-only reverse
  claim from a wallet with zero BTC. Actual RGB allocations and consignments
  settle; all issued units are conserved across the three wallets.
- Private recovery state is persisted before payment/broadcast and ignored by
  Git. The example includes pinned dependencies, isolated Compose services,
  reproduction instructions and a sanitized successful-run report. Its local
  price feed supplies deterministic test quotes.

### Added — USDT-RGB wire compatibility fixtures

- Frozen maker API requests, pair cards and create responses, generated through
  the maker router at `49c6ce2`; six-network recipient vectors use pinned rgb-lib.
- SDK contract tests check response bindings, tampering and the maker's reference
  claim PSBT/fee budget. A separate maker companion PR checks the same vectors
  in its CI. Fixtures use mocked wallet/chain state; the separate native regtest
  example validates live RGB transfers.
- RGB validation now rejects noncanonical leaf scripts and leaf versions; the
  frozen-response mutation tests exposed that these fields were previously ignored.
- Clarified pair amount units: limits use input units, rates convert input to
  output units, and miner fees use output units.

### Added — USDT-RGB bindings

- UniFFI/Python and wasm/TypeScript expose RGB PSBT preparation, immutable
  funding, and colored claim/refund finalization. Finalization returns a base64
  PSBT and a transaction only when every input is final.
- Native create request records accept optional `rgb_contract_id`; wasm create
  methods accept optional third argument `rgbContractId`. USDT-RGB routes require
  this caller-pinned contract before posting and validate the response against it.
  BTC and Liquid calls retain their existing defaults. RGB chain swaps are refused.
- The native binding exposes `BtcLikeTransaction.from_hex_bitcoin` for local lock
  discovery and maps the typed `RgbFeeInputRequired` error. Existing FFI error
  variant indices are preserved.
- After `PreparedRgbSpend::fund`, `template()` returns the frozen funded PSBT,
  its HTLC input index and `requires_funding = false`; the original spend is unchanged.
- Synthetic Python and JavaScript binding tests cover both RGB directions,
  local contract pins, wrong allocations and caller-funded refunds. These do not
  validate RGB consignments or replace the separate live rgb-lib regtest tests.

### Fixed — account-key restore path

TypeScript `SwapMasterKey.restore(client, gapLimit?)` and
`restoreIndex(client, gapLimit?)` explicitly use `"m"` with the account xpub, so
discovery searches the same child keys as `deriveSwapKey`. Low-level restore
methods retain their explicit path option for callers using root xpubs.

### Cooperative refund authorization and signed credential recovery

Cooperative Bitcoin/Liquid submarine and chain refunds now forward the per-swap
`swapAuth` credential through `TxParams.swapAuth` in TypeScript/WASM and
`TransactionOptions.swap_auth` in UniFFI (`with_swap_auth` in Rust). Upstream
Boltz calls can still omit it. Low-level Rust refund methods keep their existing
signatures; authenticated variants add `_with_swap_auth`. Rust callers building
`Cooperative` literals must add `swap_auth: None` or their saved credential.

`SwapClient.recoverSwapAuth(swapId, keysSecretHex)` (Rust/UniFFI:
`recover_swap_auth`) requests a short-lived maker challenge and signs a
purpose-specific message with a restored taker key, recovering the existing
credential without revealing it to XPUB-only restore callers. Requires maker's
new `/auth/challenge` and `/auth/recover` endpoints. Save the returned credential
and pass it to cooperative refunds or `acceptQuote`.

### Fixed — the Arkade venue accepts and runs on `@arkade-os/swap` 0.0.21–0.0.24

The `@arkade-os/swap` peer was `^0.0.20`, which on a 0.0.x version admits
0.0.20 alone, so a host on 0.0.24 could not install `@kaleidorg/swap-sdk`
beside it. Widening the range alone would not have been enough. 0.0.21 moved
the lockup's VTXO read from the indexer to the wallet's contract manager:
`findLockupVtxos` takes a `getContractsWithVtxos` source where it took a
`getVtxos` one, and `RfqSwapManagerDeps.contracts` became required. The venue
still passed the indexer to both. On 0.0.21 and later, the receive-route claim
therefore never ran and the swap stayed `funded`, and a send refund after
`refund_locktime` threw `contracts.getContractsWithVtxos is not a function`.
The manager reported both through `onSwapFailed`, which the venue does not
surface.

The venue now gives `RfqSwapManager` the wallet's contract manager beside the
indexer. Its default refund hands `findLockupVtxos` a source that answers both
reads. The same build works on 0.0.20 and on 0.0.21 to 0.0.24, and the test
suite passes against each of them with its pinned `@arkade-os/sdk`. Two new
tests drive the real `findLockupVtxos` through the default refund and through
the wallet's own contract manager. Both fail against the old venue on 0.0.24.

- The `@arkade-os/swap` peer is now `>=0.0.20 <0.1.0`. `@arkade-os/sdk` stays
  `>=0.4.74 <0.5.0`, and the dev pins move to 0.0.24 and 0.4.78. The 0.1.0
  release candidates are outside the range.
- `ArkadeIntentsVenueOptions.contractManager` is new and optional. It defaults
  to `wallet.getContractManager()`, which is resolved once, on first use. The
  new `ArkadeContractSource` type names the methods the venue calls on it.
- On every supported version, the manager now registers each lockup in the
  wallet's contract manager. 0.0.20 already did this whenever it was given a
  contract manager.

`@kaleidorg/swap-sdk-react-native` keeps `@arkade-os/swap ^0.0.20`. Its peer
range still admits `@kaleidorg/swap-sdk` 0.10.0, which fails on 0.0.21 and
later, so its range can widen only once it requires a release with this fix.

### Fixed — `PayThroughClient` works in browsers without an injected `fetch`

In 0.10.0, a client built without the `fetch` option stored the global `fetch`
and called it as a method of the client. Browsers reject a `fetch` whose `this`
is not the global, so every `create` and `status` threw
`TypeError: Failed to execute 'fetch' on 'Window': Illegal invocation`. That
includes the README example. Node accepts any `this`, and every test injected
its own `fetch`, so CI never saw it. The default now calls the global `fetch`
unbound. An injected `fetch` is called as before. A new test stands in a
`fetch` that checks `this` the way a browser's does.

### Changed — documentation

The 0.10.0 entry below was corrected after that release was tagged:

- It said the new `VERSIONING.md` ranges take this release's patches. They
  cannot, because `^0.9.0` stops below 0.10.0.
- It said `scripts/check_release_workflow.py` enforces all of the new release
  gating. The script does not check the wait step's logging, retry budget or
  completeness comparison.
- It gave the batch-sweep wait as at most 50 seconds. The bound is 55.
- It now says that TypeScript and Python callers get the stricter validation
  too.
- It now lists two more breaking changes: the checks a caller can now fail,
  and the new field on the core `RefundDetails`.
- It now names the new public validation helpers, and the pay-through client's
  error, trust and URL rules.

The 0.9.0 entry said 0.9.1 would move the React Native peer ranges. It now says
0.10.0. The GitHub release for v0.10.0 still carries the notes as tagged.

`VERSIONING.md` now writes its range examples as `^0.10.0` and `~=0.10.0`. It
used to name `0.9.1` as the patch a `^0.9.0` range picks up, and 0.9.1 was never
released.

## [0.10.0] - 2026-09-24

This release also ships the untagged 0.9.1 (#92): the last three entries below
were prepared for it.

### BREAKING — Rust core: chain-swap validation takes the preimage hash, and the upstream merge's API changes

Only the Rust crate and the UniFFI records change signature. The TypeScript and
Python call sites are unchanged, because the bindings already hold the preimage
hash and pass it through. The stricter checks in the last row apply to every
binding.

| Was | Now | Migration |
|---|---|---|
| `CreateChainResponse::validate(claim, refund, from, to)` | `validate(claim, refund, from, to, &preimage_hash)` | pass the `preimage_hash` you created the swap with; the same applies to `validate_with_currency` and `validate_with_currency_and_asset_context`, after `to_chain` |
| `BtcSwapTx { .. }`, `LiquidSwapTx { .. }` struct literals | new public field `additional_outputs` | add `additional_outputs: Vec::new()`; the constructors already set it |
| `SwapScriptCommon` | new required method `receiver_pubkey` | implement it on any external implementor (both in-crate types do) |
| `swaps::bitcoin::bytes_to_u32_little_endian` | removed | timelocks are decoded by the strict script-number parser inside the script constructors |
| `From<Chain> for Network` returned `Mainnet` for every chain | returns the chain's own network | callers relying on `Mainnet` for testnet, signet or regtest must match on the chain instead |
| `swaps::boltz::RefundDetails` and the UniFFI `RefundDetails` record | gain `amount: Option<u64>` | add `amount` to Rust struct literals; Kotlin, Swift and Python constructors take the new field |
| Create responses, fetched lockups, claim preimages and spend outputs were checked only in part | each is rejected when it fails a check listed under **Security** below | nothing, against a conforming maker. A claim or refund whose explicit primary output would be dust now fails instead of building a transaction that cannot relay. A Liquid claim or refund address must be on the client's network |

There is no deprecation window, for the reason 0.9.0 gave: nothing outside
this organization consumes the SDK, and a `0.x` caret pin never crosses a
minor. For the `validate` change there is a second reason. The old signature
cannot check the chain-swap hashlock, so keeping it alive would keep the gap
this release closes.

### Security — swap responses are checked on every route, merged from upstream boltz-rust

This merges `SatoshiPortal/boltz-rust` trunk as of 2026-09-09 (fork point
`f30dfe2`). Its validation hardening closes gaps the fork still had:

- A create response is rejected unless its script's hashlock is
  `HASH160` of the requested preimage hash. Before, only the Liquid submarine
  route checked this. Bitcoin submarine, both reverse routes and both legs of
  a chain swap took the maker's hashlock on trust.
- Timelocks are decoded as minimal, non-negative script numbers and must be
  block heights equal to the response's `timeoutBlockHeight`.
- A lockup transaction fetched from the maker must hash to the transaction id
  the maker names for it.
- A claim refuses a preimage that does not hash to the script's hashlock.
- Cooperative signing refuses a counterparty key that is not the script's.
- Liquid claim and refund addresses are parsed against the client's network.
- Explicit outputs below the dust limit for their script type are rejected on
  Bitcoin and Liquid, the computed remainder included. Such a transaction
  cannot relay, and a cooperative claim has already revealed the preimage.
- `Debug` output leaves secrets out: `SwapMasterKey` omits the mnemonic and
  xprv, `Preimage` the preimage, `LiquidSwapScript` the blinding key, and
  `DirectTxOptions` and `TransactionOptions` the keys they hold.

The checks live in the core crate. TypeScript callers get the same rejections
through the WASM build, and Python and mobile callers through UniFFI, without a
code change.

Three helpers are public for code that builds swaps by hand:

- `verify_submarine_preimage` checks a submarine preimage against its invoice.
- `Preimage::hash160_from_sha256` derives the hashlock that a preimage hash
  commits to.
- `BtcSwapTx::validate_lockup_amount` compares a Bitcoin lockup with the
  expected amount.

The KaleidoSwap signet maker passes every new check: all five advertised
routes validate, and funded reverse BTC→L-BTC and chain BTC→L-USDT settled.

### Added — multi-output claims and refunds

`BtcSwapTx::with_additional_outputs`, `LiquidSwapTx::with_additional_outputs`
and `TransactionOptions::with_additional_outputs` pay fixed amounts to extra
addresses. The primary output receives the remainder. Liquid claims order
outputs `[primary, additions.., fee]` and refunds `[fee, primary, additions..]`.
A blinded Liquid spend needs confidential additional addresses, and an explicit
one needs explicit addresses. The caller-funded L-USDT PSET flow refuses
additional outputs. `RefundDetails` gains `amount`, and
`SwapScript::from_bitcoin` / `from_liquid` rebuild a swap script restored from
storage.

### Added — `@kaleidorg/swap-sdk/pay-through`, a client for the maker's pay-through API

`PayThroughClient` needs no WASM initialization. `create` calls
`POST /v2/swap/pay` and `status` calls `GET /v2/swap/{id}`. The maker has to
enable `swap.pay_through_enabled`. The Lightning payment is held until the
maker broadcasts the address payout. That payout has no hash lock, so the maker
is trusted for that leg.

`create` checks the maker's terms before the caller pays. It refuses:

- another destination;
- a different `invoiceAmount`;
- less than the requested `payoutAmount`;
- another `asset`;
- an invoice whose amount or payment hash differs from the terms.

It does not check the invoice's signature, network or expiry, or the fees. So
when the request names `invoiceAmount`, the maker sets the payout amount.

`makerUrl` must be an HTTPS URL ending in `/v2`, and HTTP is allowed only on
loopback. An `apiKey` is refused outside Node, Deno and Bun. Requests time out
(30 s by default) and take an abort signal.

A `PayThroughApiError` with a 4xx status means nothing was created. A 5xx, a
timeout or a network error leaves the outcome unknown. The API has no
idempotency key, so a lost create response must not be retried blindly.

`decodeBolt11` is also exported. It reads an invoice's amount and payment hash,
and does not verify the signature.

### Fixed — test suite: the regtest submarine tests no longer race Boltz's batch sweep

`liquid_v2_submarine_esplora` once failed in CI (#59) with
`400 swap not eligible for a cooperative claim broadcast`. The regtest Boltz
backend batch-claims the swaps it has deferred every quarter hour, on the
minute. That run reached its cooperative claim at 11:00:00 UTC, so the sweep
claimed the swap between our request for the claim details and our partial
signature. Boltz's refusal was correct, and the swap still completed. The test
failed because the cooperative path it asserts never ran.

A submarine swap headed for a cooperative claim now starts only when no sweep
can fire in the next 45 seconds, allowing 5 seconds of clock skew either side.
Otherwise it waits, which happens for about one swap in sixteen and lasts at
most 55 seconds. The claim is still asserted on every run, not tolerated when
it fails. Chain swaps are not exposed to this race, and nothing outside
`tests/` changes.

The `BorrowMutError` panics reported in the same run came from the LND test
helper and were fixed separately in #79. They never failed a test.

### Fixed — the React Native package's Arkade entry gets the mainnet send fix

`@kaleidorg/swap-sdk-react-native/arkade` re-exports `@kaleidorg/swap-sdk/arkade`.
In 0.9.0 its peer range still pinned that package to `^0.7.0`. That kept the
venue on `@arkade-os/swap` 0.0.14, whose mainnet Lightning sends fail with
`AddressMismatch`, and put `@kaleidorg/swap-sdk@0.9.0` outside the range.

**Migration:** the React Native package's peer ranges move to
`@kaleidorg/swap-sdk >=0.9.0 <0.11.0`, `@arkade-os/swap ^0.0.20` and
`@arkade-os/sdk >=0.4.74 <0.5.0`. A host that uses the `/arkade` entry bumps all
three together. The `@kaleidorg/swap-sdk` range spans two minors because the
Arkade entry is identical in 0.9 and 0.10, and a `0.x` caret range would have
refused 0.10.0. All three peers stay optional, so a host that does not use that
entry installs nothing new.

### Fixed — release engineering: nothing is public before the release is approved

The release review used to arrive only after the GitHub release was already
public. `publish-github-release` had no environment, and the npm and PyPI jobs
were the only ones that asked for approval. v0.9.0 therefore sat for half an hour as a
public GitHub release, marked latest, while both registries waited on a
reviewer. For the React Native package that is the half-published state 0.8.0
broke on, reached from the other side.

The GitHub release now sits behind the same `release` environment review as
the registries, and one approval releases all three. The order #75 set, with
the release first, is held by a **Wait for the complete GitHub release** step in
each registry job instead of a `needs:` edge. That edge would start the registry
jobs only after the release job finished, and GitHub would then ask for a second
approval. Each registry job publishes only once the release is public and
carries every file in the sealed bundle. Each attempt logs what it got, and a
401 or 403 fails at once rather than waiting. If the release job fails, both
registry jobs time out and publish nothing. `docs/releasing.md` describes all
of this.

`scripts/check_release_workflow.py` fails the build in these cases:

- a publishing job loses the `release` environment;
- either registry job loses the wait step;
- either registry job runs the wait after publishing;
- either registry job gains the `needs:` edge that would split the approval.

The script does not check the per-attempt logging, the retry budget or the
completeness comparison.

### Changed — documentation

The root README named `BoltzClient` and `BoltzWsApi` as the TypeScript client
surface, although 0.9.0 removed both names. It now names `SwapClient` and
`SwapWsApi`.

`VERSIONING.md` said a caret range on a `0.x` package crosses minors, and
told consumers to pin an exact version for that reason. It does not cross
them: `^0.9.0` means `>=0.9.0 <0.10.0`, and the 0.9.0 entry below relies on
exactly that. The document now recommends a caret range on the minor you have
tested, or `~=` in Python. Such a range takes that minor's patches and never
takes the next minor. Reaching this release therefore takes a deliberate edit
to `^0.10.0` or `~=0.10.0`, which its breaking changes call for anyway.

The 0.9.0 entry below was completed after that release was tagged. It now
covers the release-engineering fixes, the new versioning and security policies,
the TypeScript examples, the Boltz-named spellings still on the UniFFI surface,
the `@arkade-os` peer ranges as a breaking change, and the React Native
package's `@kaleidorg/swap-sdk` peer range. The GitHub release for v0.9.0 still
carries the notes as tagged.

## [0.9.0] - 2026-09-23

### BREAKING — the binding surfaces stop saying Boltz

The client a partner writes was called `BoltzClient`. It speaks the Boltz
protocol and can be pointed at Boltz's own API, which is where the name came
from — but the name in an integrator's code should say whose SDK this is, not
whose wire format it inherited. That provenance is recorded in the README and
the LICENSE, in full, and it stays there.

| Was | Now |
|---|---|
| `BoltzClient` | `SwapClient` |
| `BoltzWsApi` | `SwapWsApi` |
| `BoltzWsUpdates` | `SwapWsUpdates` |
| `TxParams.boltzBaseUrl`, `LiquidPsetParams.boltzBaseUrl` | `makerBaseUrl` |
| `TxParams.boltzTimeoutSecs`, `LiquidPsetParams.boltzTimeoutSecs` | `makerTimeoutSecs` |

**Migration:** rename the symbols and the two fields. There is no alias — the
old names are gone.

A deprecation window would have bought nothing here. Nothing outside this
organization consumes the SDK, and every internal consumer pins `^0.7.0`,
which a `0.x` caret range never carries across a minor: no build breaks on this
release, and each repository pays a small edit when it chooses to bump. Keeping
the old vocabulary exported would only have kept it alive in new code.

Passing the old `boltzBaseUrl` fails with a message naming both spellings. The
wasm boundary still deserializes the original field names — the rename lives in
the TypeScript layer, which is the layer that can be typechecked — and without
that check the binding answers `invalid type: unit value, expected a string`,
which names no field and reads like an SDK bug.

The Python and mobile surfaces are renamed the same way: the UniFFI types
`BoltzApiClientV2`, `BoltzWsApi` and `BoltzWsUpdates` are now `SwapClient`,
`SwapWsApi` and `SwapWsUpdates`. In Python that is
`kaleidorg_swap_sdk.SwapClient.default(network)`.

Unchanged: the core crate. `kaleidorg_swap_sdk::swaps::boltz::BoltzApiClientV2`
keeps its name — it lives in a module called `boltz` and is the Boltz API v2
client, which is what it is. The rename covers the surfaces a partner types,
not the protocol implementation behind them. The wasm-internal symbol is
likewise untouched: TypeScript maps it in one line and no consumer sees it.

Two Boltz-named spellings survive on the UniFFI surface. The field that
carries the client in `SwapTransactionParams` and `LiquidPsetParams` is still
`boltz_api`, so Python still writes `boltz_api=client`, although the TypeScript
fields in the same position were renamed. `BoltzWsConfig` is also still
exported as a record, though no exported function takes it.

Also breaking, and described below: the `@arkade-os/swap` and `@arkade-os/sdk`
peer ranges move up. A host still on `@arkade-os/swap` 0.0.14 has to bump both
before `@kaleidorg/swap-sdk@0.9.0` will install beside them.

### Fixed — Arkade → Lightning quotes from the mainnet solver can be funded again

Every `prepareLightningSend` against Ark Labs' mainnet solver failed with
`AddressMismatch`: the solver quotes a lockup that `@arkade-os/swap` 0.0.14
cannot derive, so the venue refused, correctly, to fund an address it could
not verify. `@arkade-os/swap` 0.0.20 derives the solver's address again, and
700- and 5,000-sat quotes now prepare end to end on mainnet.

**Migration:** the peer ranges move to `^0.0.20` for `@arkade-os/swap` and
`>=0.4.74 <0.5.0` for `@arkade-os/sdk`, the SDK line 0.0.20 pins. A 0.0.x caret
admits one patch only, so a host still on 0.0.14 has to bump both.
`@kaleidorg/swap-sdk-react-native` re-exports this venue and keeps the 0.0.14
pins until it can depend on a published SDK release that carries this fix. Its
`@kaleidorg/swap-sdk` peer also stays `^0.7.0`, so
`@kaleidorg/swap-sdk-react-native/arkade` still resolves the 0.7.x venue. It
does not carry this fix, and `@kaleidorg/swap-sdk@0.9.0` falls outside that
package's peer range. 0.10.0 moves those ranges.

Two behaviours come with 0.0.20:

- Quote amounts are typed `number | string`, the string being an asset leg's
  canonical decimal. Both venue routes are sats corridors, so a quote whose
  amount is not a safe integer is now refused before a summary is built, where
  it used to become `NaN`.
- A send refund that pushes nothing is no longer resolved the moment
  `refund_locktime` passes. The manager waits out its 2-hour median-time-past
  lag first, so an empty lockup reports `cancelled` that much later.

### Fixed — a confidential lockup's blind proofs are re-checked after funding

A confidential lockup is described to the funding wallet with
`PSET_IN_EXPLICIT_ASSET`/`PSET_IN_EXPLICIT_VALUE` and the blind asset and value
proofs that tie them to the prevout's commitments. Validating the funded PSET
only required the explicit asset and amount to come back unchanged, so a wallet
that dropped a proof returned a PSET that passed every check here and that no
Elements parser will accept — the failure class 0.7.1 fixed, found one step
later and with a worse error message. The returned swap input now goes through
the same `verify_input_metadata` check the wallet's own inputs do, and a missing
or mismatched proof is named as such.

The same path also compared the returned `witness_utxo` against the lockup as it
was fetched, including the funding transaction's range and surjection proofs.
`PSET_IN_WITNESS_UTXO` carries a prevout's asset, value, nonce and script only,
so those proofs could never come back and every confidential lockup was rejected
as a changed swap input. The comparison now uses the form a PSET can carry.

Nothing changes for an explicit lockup, which is what the KaleidoSwap maker
mints today.

### Added — a way past an unreachable release archive

`@kaleidorg/swap-sdk-react-native` downloads its iOS and Android archives from
the GitHub release for its own version. Those archives live outside the registry
that served the package, so the download fails for reasons a consumer cannot do
anything about while installing: a deleted release, a degraded GitHub download,
or a network that reaches the npm registry but not `github.com`. Until now the
only way through was to build the native module from source.

`KALEIDO_SWAP_SDK_ALLOW_MISSING_NATIVE=1` now lets such an install warn and
finish without the native libraries — the same state a pnpm install without
`onlyBuiltDependencies` already produced. It is opt-in rather than the default
because npm hides a dependency's install output unless the install runs with
`--foreground-scripts`: a warning nobody sees would trade a failure that names
the problem for a linker error in the app build that does not.

The failure message itself now names the archive, the URL, the reason, and every
way forward. An archive that arrives and does not match the SHA-256 manifest, a
manifest that does not match the package, and a layout that does not match after
extraction remain hard failures whatever the variable says.

### Fixed — release engineering: the GitHub release comes before the registries

The 0.8.0 release pipeline published both npm packages and PyPI, then failed.
The check that verifies the npm publish gave up after about two minutes, while
npm was still returning 404, and that failure skipped the GitHub release. The
React Native package's `postinstall` fetches its native archives from that
release, so `@kaleidorg/swap-sdk-react-native@0.8.0` could be installed but did
not work for about 40 hours, until the jobs were re-run. That is why the
GitHub release for 0.8.0 is dated two days after this changelog entry.

- **The GitHub release is published before either registry** (#75). An npm
  version no longer exists without the release its `postinstall` downloads
  from. `docs/releasing.md` now describes the new publication order, and lint
  checks it against the workflow (#86, #89).
- **npm propagation has a budget it can finish in** (#72): eleven attempts
  that back off from 10 s to 60 s, about eight minutes, where it used to be
  12 attempts at a flat 10 s. A 401, 403 or 451 fails at once. A 404, 408, 429
  or 5xx is retried, and every attempt reports what it got.
- **Artifact downloads are retried** (#77) under the same status handling. A
  download that stops before its `Content-Length` is retried rather than kept,
  and it is written to a `.part` file until complete. Before this, a dropped
  connection showed up as a checksum mismatch.

### Added — versioning policy, security policy, and TypeScript examples

- [`VERSIONING.md`](https://github.com/kaleidoswap/swap-sdk/blob/trunk/VERSIONING.md) states what a consumer can rely on between
  releases: the `0.x` contract, how breaking changes are labelled, the
  deprecation and fix-backport policy, what `1.0` waits on, and which networks
  `forNetwork` resolves (#80).
- [`SECURITY.md`](https://github.com/kaleidoswap/swap-sdk/blob/trunk/SECURITY.md) gives a private reporting route and a threat
  model specific to this SDK (#81).
- `typescript-sdk/examples/` holds four runnable examples against the signet
  maker: the pair catalogue, a submarine swap, a reverse swap, and an Arkade
  Intents quote (#76). They import the package by name and CI typechecks them,
  so they cannot drift from the public surface.

## [0.8.0] - 2026-09-18

### Added — the UniFFI binding catches up with the browser one

The two bindings wrap the same core crate but are written by hand, and the wasm
side had drifted ahead: a mobile or native SDK generated from UniFFI today would
have shipped without a way to derive swap keys at all. The UniFFI binding now
exposes everything the wasm binding does.

- `SwapMasterKey` — BIP85 swap-key derivation from a wallet or rescue mnemonic,
  the master xpub for `swap/restore`, and the per-index keypair and preimage.
  Where the wasm binding returns hex, this returns the already-bound `KeyPair`
  and `Preimage` objects the swap-script constructors take.
- `swap_restore` / `swap_restore_index` — every swap the maker has seen for an
  xpub, and the highest derivation index it has seen. This is how a client that
  was reinstalled, or killed mid-swap, finds the claims and refunds it still
  owes.
- `get_swap`, `get_quote`, `accept_quote` — swap state with the maker's event
  history, and the chain-swap re-quote path. Without `accept_quote` a chain swap
  whose lockup arrived for the wrong amount has no route but its refund.
- `get_height`, `get_fee_estimation`, `get_mrh_bip21`, `get_submarine_tx`,
  `get_submarine_preimage`, `get_reverse_tx`, `get_chain_txs`, `get_nodes`.
- `BoltzWsApi.is_connected` — a socket that died while the app was backgrounded
  reports no error, so a client that resumes can check before it waits on
  updates that will never arrive.

`make check-binding-parity` now fails when the wasm binding exposes a capability
the UniFFI binding does not. Intentional differences are recorded with their
reason rather than left to be rediscovered.

### Added — the React Native package ships with every release

`@kaleidorg/swap-sdk-react-native` is published beside `@kaleidorg/swap-sdk`
from the same sealed bundle, and the compiled iOS and Android archives are
attached to the GitHub release, where the package's `postinstall` fetches them
and accepts each only at the SHA-256 recorded in a manifest that shipped inside
the tarball. The assembler establishes that binding before the bundle is
sealed, the GitHub-release step re-checks it from the sealed bytes, and once
the release exists a clean consumer installs the published version with
lifecycle scripts enabled — so the pipeline ends with the same `npm install` a
partner will run, and is not green until it has produced the libraries.

## [0.7.2] - 2026-09-17

### Fixed — a wallet learns before it funds that it has to blind

A confidential payout address makes blinding the payment output the funding
wallet's job: finalization requires that output back with confidential asset
and value, a non-null nonce and an ECDH pubkey, and nothing else in the flow
can supply them. A wallet that does not blind — one that adds its fee input
and change through libwally and leaves every commitment alone — could not
discover that until finalization, which for a reverse swap is after the
invoice is paid and a fee UTXO has been spent into existence.

`LiquidPsetTemplate` now carries `payment_requires_blinding`, so a wallet can
check before it funds anything and rebuild against the unconfidential form of
the address if it cannot blind. The finalization error names the output index
and both remedies instead of stating the bare fact.

Nothing changes for a wallet that does blind: that path is unaffected and
still covered by `caller_funded_pset_accepts_proven_confidential_input_payout_and_change`.

## [0.7.1] - 2026-09-16

### Fixed — the caller-funded claim PSET is parseable and fundable

An L-USDT claim is the caller-funded PSET flow: this crate builds a template,
the wallet adds L-BTC to cover the Elements fee plus change, and this crate
finalizes. No caller could get past the first step, on two counts. The
KaleidoSwap maker mints its Liquid lockups **explicit** by design, so this was
every L-USDT claim rather than an edge case.

- **The template did not parse.** `PSET_IN_EXPLICIT_VALUE` and
  `PSET_IN_EXPLICIT_ASSET` were written on the swap input unconditionally.
  Those fields reveal what a *confidential* prevout holds, and Elements
  requires each to travel with the blind proof tying it to the commitment — an
  explicit prevout has no commitment, so the proofs cannot be constructed. The
  template went out with the fields and without the proofs, which neither
  Elements Core nor libwally accepts ("Input explicit value and value proof
  must be provided together"). They are now written only for a confidential
  prevout, and omitted for an explicit one, where `witness_utxo` already states
  the asset and amount in the clear.
- **Nothing could be added to the template.**
  `PartiallySignedTransaction::from_tx` leaves `PSBT_GLOBAL_TX_MODIFIABLE`
  unset, which BIP-370 readers take as "no inputs or outputs may be added" — on
  a template whose whole purpose is to be funded by its caller. libwally
  answered the wallet's first `add_tx_input` with a bare `WALLY_EINVAL`. Now
  set to inputs-and-outputs modifiable at construction.
- Also drops the final scriptSig/witness that `Input::from_txin` copies off the
  unsigned input: empty values in `PSBT_IN_FINAL_SCRIPTSIG` and
  `PSBT_IN_FINAL_SCRIPTWITNESS` declare the input already finalized with a
  zero-length scriptSig, which is its own parse failure behind the first two.

`verify_input_metadata` reads the prevout on the explicit branch and holds any
fields that *are* present to it, so a funded PSET is checked as strictly as
before. The asymmetry with `verify_output_metadata` is deliberate and spec-correct:
`PSET_IN_EXPLICIT_*` are optional and must be paired with their proofs, while
`PSET_OUT_*` are mandatory for every output.

Proven against a live `kaleidoswap-maker-rs` regtest harness: `BTC-LN -> L-USDT`
reverse completes end to end, with the payout asserted against the node's own
balance.

**Note for callers.** Nothing here changes whether a payout address may be
confidential. A confidential payout still needs the wallet to supply the
output's blinding factors, which is blocked on
[Blockstream/lwk#177](https://github.com/Blockstream/lwk/issues/177).

## [0.7.0] - 2026-09-13

### Added — the Arkade Intents corridor, in the core

`arkade:BTC <-> lightning:BTC` has never been a Boltz-shaped route: the maker
serves it as an RFQ over `POST /v1/swap` and `GET /v1/rfq/{id}`, beside its
`/v2` surface. Until now that wire existed in this SDK only behind the
`@kaleidorg/swap-sdk/arkade` venue — TypeScript only, and only with
`@arkade-os/swap` and an Ark wallet in hand. A Python host, a server, or a
browser reading the maker's catalogue could see `ARKD` published and could do
nothing with it but fail: `createReverseSwap({ to: "ARKD" })` was refused in
the wasm with `unsupported Boltz asset 'ARKD'`.

The corridor is now a first-class client in the Rust core, and reaches every
binding:

- **Rust** — `kaleidorg_swap_sdk::corridor`: typed `LightningSendRequest` /
  `LightningReceiveRequest` builders, `RfqQuote` / `RfqRefusal` / `RfqStatus`,
  and on `BoltzApiClientV2` (so `KaleidoMakerClient` too, through `Deref`):
  `quote_lightning_send`, `quote_lightning_receive`, `request_rfq`,
  `rfq_status`, `corridor_root`. The organization API key rides on `/v1/swap`
  exactly as on `/v2/swap/*` — the maker attributes both.
- **Python** — the same five methods on `BoltzApiClientV2`, plus
  `new_rfq_id()`. `RfqAnswer` is a record with `quote` / `refusal` optionals,
  exactly one set.
- **TypeScript** — `IntentsCorridor` over a `BoltzClient`, `newRfqId()`,
  `isRfqQuote()`, `RFQ_TERMINAL_STATES`, and typed `RfqQuote` / `RfqStatus` /
  request interfaces. `./arkade` gains `kaleidoswapHttpTransport(makerUrl)`,
  so a venue is built from the same `makerUrl` as everything else.

Two decisions worth knowing about:

**A refusal is an answer, not an error.** The maker answers a refusal with
`200` and `type: "rfq_refusal"` — a priced decision — so every binding returns
it as a value (`RfqAnswer::Refusal`, `answer.refusal`, `isRfqQuote(answer)
=== false`) rather than throwing. Only a transport fault or an unparseable body
is an error. A `reason` this SDK has not heard of parses as `Unknown` /
`"unknown"`: a refusal is still a refusal.

**Corridor payloads keep the wire's snake_case, unlike the camelCase Boltz
DTOs.** A quote from this SDK is structurally the `RfqQuote` that
`@arkade-os/swap`'s `assertFundable`, `verifyLockupAddress` and
`deriveLightningReceive` take, so it crosses into the `./arkade` venue with no
rename. 64-bit amounts and timestamps are `bigint` in TypeScript, like every
other u64 at that boundary.

**Pre-commit checks are on the quote.** `RfqQuote::assert_fundable(now)`
(send: 90-minute headroom before the refund deadline, quote still valid),
`verify_receive_invoice(payment_hash)` (receive: the maker's invoice pays
*our* hash for exactly `from_amount`) and `assert_receivable(...)` (receive:
30-minute claim window measured from the *pay deadline*, optional price
ceiling) mirror the SDK's gates. They exist because funding a quote is
accepting it — there is no accept message — so the moment before value moves
is the only one that matters.

**Where the corridor lives is derived, not configured.** `/v1` is a sibling
of `/v2`, so `corridor_root_from_maker_url("https://maker/v2")` is
`"https://maker"`. The `/v2` suffix is required rather than stripped when
present: guessing an origin would send a request — and the API key on it —
somewhere the caller did not name. The TypeScript `corridorRootFromMakerUrl`
applies the identical rule and a test pins the two against each other.

### Changed

- `createSubmarineSwap` / `createReverseSwap` with an `ARKD` leg still refuse
  before any I/O, but the message now says why and where to go — the maker
  publishes the symbol, so a caller reading the catalogue arrives with a
  route it was shown.

## [0.6.0] - 2026-09-11

### Breaking — pair maps keep every currency the server sends

`GetSubmarinePairsResponse` and `GetChainPairsResponse` modelled the pair map
as a struct with one field per source currency — `BTC`, `L-BTC`, `L-USDT` for
submarine; `BTC`, `L-BTC` for chain. Serde drops a key with no matching field,
and an unknown key is not an error, so a route the server published never
reached the caller. The map simply came back shorter, with nothing to say why.

Against a maker publishing four source currencies on both endpoints:

| | before | after |
|---|---|---|
| `submarine_pairs()` | `BTC, L-BTC, L-USDT` | `ARKD, BTC, L-BTC, L-USDT` |
| `chain_pairs()` | `BTC, L-BTC` | `ARKD, BTC, L-BTC, L-USDT` |

`ARKD → BTC` was a live, quotable submarine route that no caller of this SDK
could see.

Only the **source** side was affected, which is what made it look
intermittent. Reverse routes are all `BTC → X`: their source is the one field
that existed, and the destination rode through the inner `HashMap`, so
`BTC → ARKD` always worked. Same venue, opposite direction, different
outcome. The same asymmetry meant adding a destination venue was free while
adding a source venue required a release of this crate.

`GetReversePairsResponse` had nothing to lose to the bug, then, but it moves
to the same map anyway: one shape across the three pair endpoints, and a
source venue added to reverse later cannot reintroduce the same silent drop.
That makes it a breaking change for reverse callers too — see below.

The outer level is now a map, so an unrecognised currency round-trips instead
of vanishing. A new venue is a server-side change alone.

**What does not move.** `#[serde(transparent)]` keeps the wire shape
byte-identical in both directions. `bindings-wasm` serializes maps as objects,
so the JavaScript shape is unchanged — callers read the same object and simply
find more keys in it. The typed accessors (`get_btc_to_lbtc_pair`,
`get_lbtc_to_btc_pair`, `get_lusdt_to_btc_pair` and the rest) are unchanged and
now resolve through the map, so Rust callers using those need no edit. A named
field keeps the `#[uniffi::remote(Record)]` mirrors valid; the generated Python
glue gains map-of-map converters and is regenerated in this release.

**What breaks.** Direct field access, on **all three** pair responses —
`GetSubmarinePairsResponse` (`btc`, `lbtc`, `lusdt`),
`GetChainPairsResponse` (`btc`, `lbtc`) and `GetReversePairsResponse` (`btc`).
Each is replaced by a single `pairs` field, keyed by the currency string the
server sends, plus a `get(from, to)` lookup for currencies that have no named
accessor:

```rust
// before
let pair = pairs.lusdt.get("BTC");
// after
let pair = pairs.get("L-USDT", "BTC");
// or, unchanged
let pair = pairs.get_lusdt_to_btc_pair();

// reverse breaks the same way
let pair = reverse_pairs.btc.get("L-USDT");     // before
let pair = reverse_pairs.get("BTC", "L-USDT");  // after
```

This surfaces differently per language. Rust callers get a compile error.
Python callers get a runtime `AttributeError`: the uniffi records are
regenerated, so `response.btc` is simply gone and `response.pairs` — a
`dict[str, dict[str, Pair]]` — takes its place. JavaScript callers are
unaffected, as above.

`GetNodesResponse` has the same shape and is deliberately left alone: the
maker serves exactly one currency there, so nothing is being dropped, and
changing it would break callers for no gain.

### Breaking — Arkade swap phases gained a `failed` state

`@arkade-os/swap` moves from `^0.0.3` to `^0.0.14`, and `ArkadeIntentsVenue`
now wraps that line's own `RfqSwapManager` instead of hand-rolling the same
phase/reconcile state machine — chain polling, claim and refund dispatch,
terminal-state bookkeeping.

Both are optional peer dependencies, so this only affects callers who install
them. The `@arkade-os/sdk` floor moves with it, `>=0.4.60 <0.5.0` to
`>=0.4.71 <0.5.0`: a caller pinned between `0.4.60` and `0.4.70` has to move
up to `0.4.71` or later to satisfy the peer range.

`ArkadeSwapPhase` and `ReconcileReport` each gain a `"failed"` value: an action
that kept failing until its window closed, which the previous hand-rolled loop
had no equivalent for. The addition is additive to the type, but a downstream
exhaustive `switch` over either needs a new arm.

The manager is kept private and driven only through `addSwap()` / `poll()`,
never `start()` / `stop()`. Its own timer is a `setTimeout` loop that would not
survive an MV3 service worker being killed, so the host's scheduler — the one
already calling `reconcile()` — stays the only timer in the system.

The `ArkadeSwapStore` / `ArkadeSwapRecord` persistence contract is preserved;
only additive fields were introduced, so an existing store implementation keeps
working unmodified. `VHTLC.ScriptV2` gained a third covenant leaf in this SDK
line, and a serialized record carrying no `legacy` marker decodes as the
pre-existing eight-leaf shape rather than the new nine-leaf one — an
already-funded lockup keeps rebuilding the address it was actually funded at
instead of drifting to a different one.

Not yet exercised against a live solver on signet.

### Fixed — a claim address for the wrong network was accepted

`BtcSwapTx::new_claim_with_utxo` called `is_valid_for_network` and discarded
the result before `assume_checked()`, so a claim address belonging to a
different network passed validation silently. `new_refund` already guarded this
correctly; the claim path now matches it and returns `Error::Address` instead.

### Fixed — a pending cooperative claim no longer breaks the chain status stream

`ChainSwapStates` was missing `TransactionClaimPending`
(`transaction.claim.pending`), which the server can emit for taproot
cooperative-claim chain swaps. Receiving it failed status-stream
deserialization outright; the variant now exists.

## [0.5.0] - 2026-09-08

### Fixed — `Error` implements `std::error::Error`

It derived `Debug` and implemented `Display`, but not `std::error::Error` — so
`?` could not lift a library error into `Box<dyn std::error::Error>` or
`anyhow::Result`, and it could not be a `source()` inside a caller's own error
type. Every consumer needed a `map_err` at each call site to work around it.

`source()` forwards *past* the error a variant wraps, to that error's own cause,
rather than handing the wrapped error back. This enum's `Display` is already
that error's text — `JSON(serde_json::Error)` adds no context of its own — so
returning it as the cause would make a reported chain print one message at two
levels, once as the error and again as what caused it. Forwarding is the
`#[error(transparent)]` semantic, and what `std::io::Error` itself does with a
custom payload. A malformed extended key reports

```
base58 encoding error

Caused by:
    0: incorrect checksum
    1: base58 checksum 0xf67f4ccf does not match expected 0x6639937d
```

Most wrapped types have no cause of their own, so `source()` answers `None` for
them; `BIP32` and `BitcoinEncode` are the two that go deeper. `Bolt11` and
`BIP85` report none because their upstream types do not implement the trait at
all, and the `String` variants because whatever produced them was flattened when
it was converted. All of them still carry their text in `Display`.

No message text moves. `Display` and `message()` render exactly what they did
before, which is what every binding surface depends on — `bindings` maps through
`message()`, and `bindings-wasm` uses both it and `Display` (`arg_err` and
`internal_err` are generic over `Display`). A test pins this per variant against
the wrapped error's own text.

Note for anyone holding this error behind `Box<dyn std::error::Error>`:
`source()` yields the wrapped error's cause, not the wrapped error, so
downcasting through the chain to e.g. `serde_json::Error` will not resolve. Match
the variant instead — `Error::JSON(e)` — which is the idiomatic path here.

`src/error.rs` gains the test module it had none of: six tests covering the
absence of a repeated message, `Display` text held per variant, a forwarded
cause actually reached, the deliberate `None`s, and `?` lifting into both
`Box<dyn Error>` and `anyhow::Result`.

### Breaking — a failed request keeps the reason it failed

`Error::HTTP` held a `String`, produced by `From<reqwest::Error>` as
`value.to_string()`. reqwest 0.12's `Display` renders only its own layer —
"error sending request for url (…)" — and never its source, so the actionable
half of every network failure was destroyed at the conversion site and could not
be recovered afterwards. A refused maker, a DNS failure and a rejected
certificate all arrived as the same sentence.

It now holds the error: `HTTP(reqwest::Error)`, with `source()` forwarding
to that error's own cause. A refused connection reports

```
error sending request for url (https://api.example.com/v2/swap)

Caused by:
    0: client error (Connect)
    1: tcp connect error
    2: Connection refused (os error 61)
```

and a name that does not resolve reaches `dns error` and the resolver's own
message. `HTTP` joins `BIP32` and `BitcoinEncode` as the variants whose chain
goes deeper than this enum, and it is the one where that pays off
operationally.

**No message text moves on this crate's own requests.** For an error from
`From<reqwest::Error>`, `Display` and `message()` still render exactly
reqwest's own layer, byte-identical to before, which is what the binding
surfaces read. The detail is *added* below, not folded into the message.

It does move on the `util::lnurl` path, and there it initially moved the wrong
way. `lnurl::Error`'s `Display` is `write!(f, "{:?}", self)`, and reqwest's
`Debug` recurses into `source`, so the old `Error::HTTP(e.to_string())`
happened to carry the whole chain inside one string — while the new
`message()` renders only reqwest's own layer. So on that path `message()` alone
now says *less* than before. Every in-repo reader of it was moved to
`message_with_causes()`, which says the same or more; a downstream caller
reading `message()` on an lnurl transport failure should do the same. There is
a test pinning both halves: that the old flattened string carried the refusal,
and that the fold still does.

`Error::message_with_causes()` is new, for a surface that can carry only a
string and so cannot walk `source()` itself — a UniFFI enum, a `js_sys::Error`,
a log line. It is `message()` followed by every cause, `: ` apart, and returns
exactly `message()` for a variant with no cause. A Rust caller reporting a
chain (`anyhow`, `eyre`, Sentry) wants `message()` and gets the layers
separately.

Migration, for a Rust caller that destructures the variant:

```rust
// Interpolating the payload compiles unchanged and renders the same text.
Err(Error::HTTP(detail)) => log::warn!("request failed: {detail}"),
// Code that wanted the `String` itself now has to render it.
Err(Error::HTTP(detail)) => remember(detail.to_string()),
// And this is what the change is for.
Err(error @ Error::HTTP(_)) => log::warn!("request failed: {}", error.message_with_causes()),
```

Anything that stored or matched on the `String` itself needs `.to_string()` (or
`message_with_causes()`), so the next release is a minor bump rather than a
patch.

One consequence with no migration, because there is no substitute:
`Error::HTTP` can no longer be *constructed* outside this crate. reqwest's
error constructors are `pub(crate)`, and `#[non_exhaustive]` sits on the enum
rather than the variant, so downstream code that built one for its own tests or
mocks — `Error::HTTP("simulated timeout".to_string())` — has no replacement
expression. Such a test needs a real failed request (a refused loopback port
works, as this crate's own tests do it) or a different variant, such as
`Error::Generic`. In exchange the caller reaches reqwest's own classification, which no
string could answer: `is_timeout()`, `is_connect()`, `is_decode()`, `status()`,
`url()`. `reqwest` is already re-exported from this crate's root, so the variant
exposes nothing that was not already public.

On the bindings, Python, Kotlin and Swift now receive the causes: `bindings`
maps `HTTP` through `message_with_causes()`, so `Error.Http` reads "error
sending request for url (…): client error (Connect): …" instead of stopping at
the first clause. The WebAssembly surface is unchanged — `core_err` renders
`message()` for every variant, and moving that would move every *other*
variant's message too; a JS caller that wants the causes can be given
`message_with_causes()` deliberately.

The other `String` variants (`Hex`, `Address`, `Blind`, `Locktime`, `Taproot`,
`Musig2`) stay flattened, and not by oversight: each is a category fed by
several unrelated upstream types — `Hex` and `Taproot` by four each — so there
is no single concrete error a variant could hold. Giving them a chain means a
`Box<dyn Error>` payload, trading the typed access `HTTP` gains for a cause
chain. `HTTP` never had to make that trade, being fed by exactly one type, which
is why it is the one that changed.

Also on this path: `util::lnurl` built `Error::HTTP` from `lnurl::Error`, which
covers that whole client and not just its socket. Only its `Reqwest` variant is
a transport failure and is what now becomes `Error::HTTP`; `InvalidLnUrl`,
`HttpResponse(404)` and `Json` are answers rather than failures to reach anyone,
and report as `Error::Generic` with the text they always rendered.

`src/error.rs` gains four tests, and `HTTP` joins the wrapped-variant table
that four existing ones iterate: the cause below a failed request is reached,
reqwest's classification survives the wrap, a refused connection on loopback
reports why it failed, and `message_with_causes` folds the chain while
`message` does not. Each was checked by mutation — reverting `source()` to
`None`, restoring the duplicate, giving `message()` its own wording, and
emptying the fold each fail the intended tests. As elsewhere in that module the
assertions avoid pinning upstream wording or chain depth.

### Added — `examples/kaleido_attribution_probe.rs`

A runnable check of the attribution path against a local maker: it parses a key
and asserts the secret is absent from both `Debug` and `redacted()`, confirms a
plaintext non-loopback maker URL is refused at construction, creates an
attributed swap through `KaleidoMakerClient` and an anonymous one through the
plain `BoltzApiClientV2`, and confirms a tampered key is answered `401` rather
than silently downgraded. Every check is an assertion, and only the maker's own
`401` counts as a refusal: a connection failure or any other status fails the
probe rather than reading as a pass.

```bash
MAKER_URL=http://127.0.0.1:9420/v2 KALEIDOSWAP_API_KEY=kld_test_… \
  cargo run --example kaleido_attribution_probe
```

## [0.4.0] - 2026-09-03

### Added — partner attribution through an organization API key

A partner organization can now have the swaps it originates attributed to it, so
the volume and fees it drives reach its own statistics
([kaleidoswap-maker-rs#319](https://github.com/kaleidoswap/kaleidoswap-maker-rs/issues/319)).
Attribution is opt-in and needs an organization API key from the KaleidoSwap
partner panel — `kld_test_…` for signet and staging, `kld_live_…` for mainnet
and production. **Nothing changes for callers who do not configure one**: every
existing constructor authenticates nothing, which is also what keeps the client
usable against a Boltz maker, where organizations do not exist.

- Rust: `kaleido::KaleidoMakerClient::new(KaleidoMakerClientOptions { maker_url,
  api_key, timeout })`, which derefs to `BoltzApiClientV2` — it is the ordinary
  client plus a credential, not a second API. `kaleido::ApiKey` parses the key
  (`FromStr`, so `"kld_test_…".parse()` works).
- Python: `BoltzApiClientV2.kaleido_maker(maker_url, api_key, timeout)`, plus
  `api_key_environment()` and `api_key_id()`.
- WebAssembly: `BoltzClient.forKaleidoMaker({ makerUrl, apiKey, timeoutSecs })`,
  plus the `apiKeyEnvironment` and `apiKeyId` getters.
- TypeScript: `createKaleidoMakerClient({ makerUrl, apiKey, timeoutSecs })`, with
  the options object typed.

Both JavaScript entry points **refuse to build in a document context**. One wasm
artifact serves Node and the browser, so there is no build-time split to make
that decision at, and an organization key in a page is readable by every
visitor. Pass `allowBrowser: true` for a deliberate exception.

The key answers *which partner organization created this swap?* and nothing
else. It authorizes no claim, no refund, no fund movement, no panel access and
no administrative operation; the per-swap `swapAuth` below is what authorizes
the outcome of a specific swap, and the two travel as separate headers.

Credential handling, on every target:

- The key goes out as `Authorization: Bearer …`, marked sensitive, so it stays
  out of hyper's header dumps and — over HTTP/2 — out of the HPACK dynamic table
  a connection-level observer or a later request on the same connection could
  index it into.
- It is bound to the configured maker origin and refused for a request addressed
  anywhere else, so it cannot reach Esplora, the Platform API, a webhook or a
  second maker. The maker URL itself must be `https` unless it is loopback: a
  bearer credential over plain HTTP is readable by anything on the path, and an
  organization key read once has to be revoked. A maker URL carrying userinfo is
  refused as well — `reqwest` turns `https://user:pw@host/v2` into an
  `Authorization: Basic …` of its own and the key would be *appended* behind it,
  so the maker would read the wrong header and record the swap as anonymous.
- Redirects are declined outright on every native path, because the SDK owns the
  policy on both constructors: `KaleidoMakerClient::new` builds its client on
  `redirect::Policy::none()`, and `with_client_builder` takes a
  `reqwest::ClientBuilder` — not a built `Client` — so it can apply the same
  policy while keeping the caller's proxy, TLS and pool settings. That shape is
  deliberate: a `Client` does not report its redirect policy and a `Response`
  carries only the URL the chain *ended* at, so a hop that detoured through
  another host and came back cannot be detected afterwards. In the browser
  `fetch` owns redirects with no knob to set, so there alone a hop off the maker
  is caught after the fact by the check below rather than prevented.
- A value that cannot be a key is rejected before any request. The maker answers
  `401` for a revoked key and for a suspended organization too, so a typo or a
  truncated paste would otherwise be indistinguishable from those.
- Nothing renders the secret. `ApiKey`'s `Debug` prints
  `kld_test_<key_id>_<redacted>` and `BoltzApiClientV2`'s `Debug` inherits that;
  Python and JS expose `api_key_id`/`api_key_environment` and no accessor for the
  secret at all. `Zeroizing` wipes the stored copy and the per-request buffer,
  which bounds the exposure without ending it — the header value each request
  carries is outside the type's control.
- A response that arrives from a host the client never addressed now fails for
  an authenticated client rather than being parsed, and the error says what to do
  about each credential, because the reactions differ. `X-Swap-Auth` is a custom
  header and always follows the hop, so the swap is burnt. `Authorization` is
  stripped by the redirect — but on `reqwest`'s rule, which compares host and
  port and **ignores the scheme**, so an `https` maker redirected to
  `http://same-host:443/…` re-sends the key in the clear. The advice is chosen
  from that rule rather than from the SDK's stricter notion of an origin, so a
  scheme-only hop says *revoke the key* instead of promising there is nothing to
  revoke. (Browsers are stricter still — `fetch` treats a scheme change as
  cross-origin — so the advice is pessimistic there, never wrong.) Neither branch
  claims more than the final URL can support: `reqwest` applies its rule per hop
  and a `Response` exposes no hop list, so the reassuring branch says the key did
  not travel *to that host* and names the multi-hop chain — where an earlier
  scheme-only hop would have kept it — as one to treat the key as exposed.

**Browsers are out of scope for this release.** An organization key has no
origin binding and no per-key rate limit, so one embedded in browser JavaScript
is visible to every visitor, who can attribute their own swaps to — or exhaust
the limits of — an organization that is not theirs. Keep the key in server-side
configuration; a publishable attribution key is a separate, later concept.

### Breaking — chain re-quote acceptance carries the per-swap `swapAuth`

`POST /v2/swap/chain/{id}/quote` accepts the maker's re-quote and commits the
maker's payout at the re-quoted amount. It was authorized by knowledge of the
swap id alone — and the id is not a secret: create returns it, every status poll
carries it in the path, and it appears in `/v2/ws`, webhooks and logs. The
KaleidoSwap maker now gates the route on a per-swap taker credential
([kaleidoswap-maker-rs#289](https://github.com/kaleidoswap/kaleidoswap-maker-rs/issues/289)).

The SDK modelled neither half of it. The credential arrives as `swapAuth` on the
create response, and the three response structs did not declare the field, so
serde dropped it and no caller could reach it; `accept_quote` had no way to send
a header at all. Against a gated maker the call returns `401 invalid_swap_auth`,
and **no other route resolves the re-quote** — the swap sits until it expires
into its refund path.

- `CreateSubmarineResponse`, `CreateReverseResponse` and `CreateChainResponse`
  now carry `swap_auth: Option<String>`. `Option` because this is a KaleidoSwap
  extension: upstream Boltz declares no auth on the route and sends no field.
- `accept_quote` sends it in `X-Swap-Auth` (exported as `SWAP_AUTH_HEADER`). A
  malformed or empty credential is rejected before the request goes out, naming
  the credential, rather than arriving as a generic send failure or a `401` that
  reads like the maker refused the swap.
- The client `BoltzApiClientV2::new` builds no longer follows redirects, and
  the header is marked sensitive. `reqwest` strips only `Authorization`,
  `Cookie` and `Proxy-Authorization` across a cross-origin hop, so a custom
  header follows a `302` to whatever host the `Location` names — against a
  plain-HTTP maker that is the credential handed to a network attacker. A `3xx`
  from the maker now surfaces as its own status instead of being chased. Build
  your own client for `with_client` with `redirect::Policy::none()`; browsers
  own redirect handling for `fetch` and expose no such knob, so a credential
  that did cross origins is reported after the fact instead — the accept fails
  naming the host it reached, so the caller knows to treat it as disclosed.
- `Debug` on the three responses is hand-written and renders
  `swap_auth: Some(<redacted>)`, so `{:?}` on a whole create response cannot put
  the credential in a log. The UniFFI-generated `__str__` still prints it — that
  is generated code — so on Python, Kotlin and Swift log the swap id.
- `GET /v2/swap/chain/{id}/quote` (`get_quote`) stays open — it reads a proposal
  the maker published and commits nothing. So the failure mode is "I can see the
  re-quote but can never accept it".
- The field crosses to Python, Kotlin and Swift as `swap_auth` too, so those
  callers can persist it. They have no `accept_quote` to spend it on yet: the
  UniFFI surface exposes no quote route at all.

**`accept_quote` takes a third argument**, so the next release is a minor bump
rather than a patch. Rust callers pass `Some(&swap_auth)`, or `None` for a maker
that issues no credential. The WebAssembly `acceptQuote(swapId, amountSat,
swapAuth?)` leaves it optional, so existing two-argument JS calls still compile
— and still get a `401` against a gated maker, which is the point.

**Callers must persist `swapAuth` with the swap.** It is issued exactly once,
and nothing re-issues it: `POST /v2/swap/restore` authenticates with an XPUB
alone and does not hand it back. Treat it as secret material — it is the taker's
full capability over that swap. A swap created before this change has no stored
credential, and recovering one is an operator action.

### Fixed — reverse swap creation sends the caller's `pairHash`

`CreateReverseRequest` carried no `pair_hash` while `CreateSubmarineRequest`
and `CreateChainRequest` both did, so serde dropped the field and the maker
received a reverse create with no rate lock. It then created the swap at
whatever the rate happened to be.

The maker enforces the lock correctly once it arrives — a wrong hash comes back
`pair_hash_mismatch`, a malformed one `invalid_length`. Neither check could run
for reverse. Measured against a live maker, the same call per swap type with a
well-formed but deliberately wrong hash:

| type | result before |
|---|---|
| submarine | `pair_hash_mismatch` |
| chain | `pair_hash_mismatch` |
| reverse | swap created |

**Callers who were passing a stale or wrong `pairHash` on a reverse create and
succeeding will now be rejected.** That is the point of the field, but it is a
visible change: the rejection is new, not the staleness. It matters most on
pairs that re-price on every call, which is exactly when the lock is load
bearing.

### Fixed — a swap status keeps the maker's history and failure fields

`GetSwapResponse` modelled only `status`, `zeroConfRejected` and `transaction`,
so serde discarded everything else the maker sends:

```json
{"events":[{"kind":"invoice_issued","ts":1786704659}],
 "failureDetails":null,"failureReason":null,
 "id":"01KZZYB138E7C3HZX7Q1YBGAQG","paymentStatus":"pending",
 "status":"swap.created","type":"reverse"}
```

Callers got the bare `status` — no history to see what a swap had done, and no
`failureReason`/`failureDetails` to say why it stopped. Anything needing the
timeline had to bypass the SDK and query the maker directly.

Now carries `id`, `type`, `paymentStatus`, `failureReason`, `failureDetails`
and `events` (a new `SwapEvent { kind, ts }`). All optional: Boltz serves none
of them, so those responses still parse, and an absent field stays absent on
the way back out rather than appearing as a null.

### Added — `isConnected()` on the WebAssembly binding

`runWsLoop` reconnects rather than returning, which is right for a long watch
but leaves a dropped socket invisible from JS: updates simply stop arriving,
indistinguishable from a swap with nothing to report, and the loop's promise
never settles because it is not a failure signal. `isConnected()` is the bit
that tells those apart.

### Fixed — `is_connected()` reports the socket rather than the loop

It tested whether `restart_sender` was `Some`. That sender is installed at the
top of *every* connection attempt, before the dial, and reinstalled on each
retry — so through an outage, with the loop cycling failed dials and
`reconnect_delay` sleeps, it answered `true` throughout.

It now tracks an explicit flag: cleared while dialling or retrying, set only
while a socket is established, cleared again when the loop exits.

**Existing Rust callers see different values.** Anything reading it as "the
loop is running" will now read false during an outage — which is the answer the
name promises, and the reason the previous value was not usable for detecting
one.

### Fixed — a response the SDK cannot parse no longer quotes the body back

`parse_json_response` answered a **2xx** response whose body failed to
deserialize with `Error::HTTPStatusNotSuccess(status, body)` — the variant a
maker *rejection* uses, carrying the whole body. `Error::message()` formats that
body verbatim, `core_err` in the WebAssembly binding turns it into a JS `Error`
message, and callers log those.

A create response is not a safe thing to log. The maker returns `swapAuth`, the
per-swap taker credential, on submarine, reverse and chain creates, and it sends
the field whether or not the SDK models it — so the leak did not depend on the
struct definition, only on the two sides disagreeing about the schema anywhere
in the response.

Two separate things were wrong, and both are fixed:

- **The variant was a lie about what happened.** A 2xx body that does not
  deserialize is now `Error::HTTPResponseBodyInvalid(StatusCode, String)`, code
  `HTTPResponseBodyInvalid` on the WebAssembly binding. The request succeeded
  and the schemas disagree; that is not a maker rejection and does not have the
  same fix.
- **The message no longer carries the body.** It carries the deserialization
  failure instead — serde's own diagnosis, which is what a developer needs:

  ```
  HTTP Response Body Invalid: 201 Created, missing field `swapTree` at line 1 column 35; body keys: id
  HTTP Response Body Invalid: 201 Created, invalid type: string "<redacted>", expected u32 at line 3 column 64; body keys: id, swapAuth, timeoutBlockHeight
  HTTP Response Body Invalid: 200 OK, unknown variant `<redacted>`, expected one of `reverse`, `submarine`, `chain` at line 1 column 51; body keys: createdAt, from, id, status, to, type
  ```

  Every value serde reads out of the body arrives in a delimited run, and both
  kinds of run are handled. A double-quoted run is a string serde echoed with
  `{:?}`, always a body value, so always replaced. A backticked run is either a
  name out of the schema — `missing field`, `expected one of` — or the value of
  an unknown enum variant, which serde renders identically; the body is what
  tells them apart, so a backticked run is replaced exactly when the body
  carries that string as a scalar. `SwapRestoreResponse::swap_type` makes the
  second case reachable today, and a credential landing in an enum-typed field
  would otherwise have survived verbatim.

  Prose outside a delimited run is never touched, so nothing can mangle the
  diagnosis. serde also names no field on a type mismatch, only a position, so
  the body's top-level keys are appended: names are the schema under dispute,
  values are the secret. Redaction happens where the error is built, so the body
  cannot escape through a caller that formats the variant's fields itself.

Non-2xx responses are unchanged and keep the body verbatim. A maker's error
payload — `invalid_swap_auth`, `pair_hash_mismatch` — is what makes those
diagnosable, and callers depend on reading it.

**Callers matching `HTTPStatusNotSuccess` to catch an unparseable success body
will stop matching it**, which is the point: that case now has its own name. On
the UniFFI bindings both variants continue to surface as `Error::Generic`, now
distinguishable by message.

One thing is deliberately given up with the body: a type mismatch reports a
line/column rather than the field name, because serde_json provides none without
a path-tracking dependency. The redaction is exact-match against the body's own
scalars, so a value serde renders differently than `serde_json` stores it — a
float, or a string carrying a backtick that ends the run early — can still leave
a fragment. Neither shape is a credential the maker issues.

### Fixed — `secp256k1_musig` is sourced from git, so a fresh resolve works again

Every `secp256k1` `0.32.0-beta.*` was yanked on 2026-08-28, superseded by the
stable `0.33` line. The MuSig2 API the cooperative-signing path needs is not in
the `secp256k1` that `bitcoin` and `elements` bundle, so this crate carries a
second copy under the `secp256k1_musig` alias — and that copy's
`^0.32.0-beta.0` requirement became one nothing on crates.io can satisfy.

This repository's own builds never noticed: cargo honours a yanked version a
`Cargo.lock` already pins, and ours pinned `0.32.0-beta.2`. **A resolution that
starts without that lock could not see the version at all** — which is what a
downstream consumer adding this SDK to their own project does, and what the
"Build as wasm dependency" job reproduces by writing a fresh lock. An exact
`=0.32.0-beta.2` would not have helped: a yank excludes a version from a fresh
resolution however precise the requirement, and only an existing lock entry
grants the exception.

The dependency now points at the rust-secp256k1 commit tagged
`secp256k1-0.32.0-beta.2` (`rev = "6e5c556e…"`), which a yank does not reach. It
is the same version the lock already held, so no call site moves and nothing in
the signing path changes. `rev` and not `tag`, because a tag can be moved, and a
version vanishing from underneath us is the class of surprise this cleans up
after.

The cost falls on the surfaces that build from source — the git-installed Rust
crate and the Python sdist. One dependency is now fetched from GitHub rather
than crates.io, so those builds need `git` and reachability to that host. The
prebuilt wheels and the npm package embed compiled artifacts and are unaffected.
It also adds a blocker to eventual crates.io publication, alongside the two in
[`docs/releasing.md`](docs/releasing.md): `cargo publish` rejects a git
dependency outright.

A stopgap, not the destination. `0.33.x` is the real fix, and its MuSig2 nonce
API differs — `SessionSecretRand::assume_unique_per_nonce_gen` takes a second
argument and `KeyAggCache::nonce_gen` changed shape, across 13 call sites in
`swaps/bitcoin.rs` and `swaps/liquid.rs`. That migration wants its own review
rather than riding along on an unblocking change.

## [0.3.0] - 2026-08-13

### Added — Arkade Intents venue (`@kaleidorg/swap-sdk/arkade`)

An optional subpath serving the Arkade Intents RFQ routes — `arkade:BTC ↔
lightning:BTC` plus the intra-Arkade asset-swap covenant — against any solver
card. It is opt-in at the bundler level: `@arkade-os/sdk` and `@arkade-os/swap`
are optional peer dependencies resolved only when the subpath is imported, so a
Boltz-only consumer never pays for the Arkade dependency graph. The imports are
static because MV3 service workers forbid dynamic `import()`.

`ArkadeIntentsVenue` exposes prepare / notifyFunded / claimReceive / refundSend
for the corridors, prepareAssetSwap / notifyAssetSwapFunded / cancelAssetSwap
for the intra-Arkade offers, and one resumable `reconcile()` the host drives
from its own scheduler — the venue owns no timers, which is what lets an MV3
popup close mid-swap.

Two properties are load-bearing rather than incidental:

- **Every recovery record is persisted before value moves.** A corridor record
  is written before the lockup is funded, and it is plain JSON end-to-end —
  including the serialized `VHTLC.ScriptV2` options — so any store can hold it
  and the covenant rebuilds byte-identically after a restart.
- **Every terminal transition is decided from chain evidence**, never from a
  local flag or a relay status message. A prepared send whose lockup is live
  self-heals to funded rather than being cancelled (the host may have broadcast
  and crashed before reporting), a receive past its refund horizon settles when
  the solver's claim daemon claimed it, and a timeout means unknown, not failed.

Asset swaps never expire: an unfilled offer stays open until a solver fills it
or the user cancels, and cancellation races a fill — a race lost to the solver
is reported as fulfilled, which is a success rather than an error.

### Breaking — map-valued responses cross to JS as plain objects, not `Map`

The change below alters the shape of values already in callers' hands, so the
next release is a minor bump rather than a patch. It is confined to the
WebAssembly binding: the Rust crate and the Python distribution never went
through this serializer and are unaffected.

`to_js` built its `serde_wasm_bindgen::Serializer` without
`serialize_maps_as_objects`, so the JS shape of a response followed the Rust type
that produced it — a struct became a plain object, a `HashMap` became a `Map`.
The pairs and nodes responses are a struct wrapping a `HashMap<String, _>`, which
put the transition *inside* a single response, with nothing in the shape to mark
where:

```js
pairs.BTC            // struct field — a property read
pairs.BTC["L-BTC"]   // HashMap entry — undefined; needed .get("L-BTC")
```

Property access on a `Map` returns `undefined` rather than throwing, so this
failed silently, and TypeScript could not catch it: these payloads are Rust-defined
and typed `any`. `submarinePairs`, `reversePairs`, `chainPairs`, and `nodes` are
the affected responses. Every map crossing the boundary is keyed by `String`, so
the conversion loses nothing, and a uniform object shape is what this binding's
docs already claimed.

Callers who worked around the old shape with `.get(key)` must switch to property
or index access. Callers who wrote what the types promised now work.

### Fixed — `derivePreimage` returns the object its declared type describes

`derivePreimage` serialized a `serde_json::json!` value, whose object variant is
a map, so it reached JS as a `Map` while its neighbour `deriveSwapKey` — built
from a real struct — arrived as a plain object. Against the `DerivedPreimage`
interface the TS SDK declares, `preimage.sha256` type-checked and read
`undefined` at runtime.

This one was the most expensive to diagnose: `sha256` is the preimage hash passed
as `preimageHash` when creating a reverse or chain swap, so the lost value
surfaced as the maker rejecting the request for a missing field, several steps
away from the SDK that dropped it. It is now a named `DerivedPreimage` struct
mirroring `DerivedKey`; nothing about a preimage has dynamic keys. The serializer
change above fixes the shape either way, but the struct is what makes the
boundary type match the declaration on both sides.

Replacing the `json!` value also surfaced that `Preimage::bytes` is an `Option`
that `json!` would have quietly rendered as `preimage: null` against a declared
`string`. `from_swap_key` always populates it, so the case was unreachable; it now
returns an error instead of a null field.

### Breaking — every rejection from the WebAssembly binding is an `Error`

The change below alters the type of a value already in callers' hands, so it is
breaking for the WebAssembly binding; the Rust crate and the Python distribution
throw nothing across this boundary and are unaffected.

`js_err` threw `JsValue::from_str(...)`, so `catch (e)` yielded a bare **string**:
no `.message`, no `.stack`, `e instanceof Error` false, and invisible to the
`isKaleidoSwapError` narrowing this package documents. That covered every
deserialization failure and every hex/enum parse, while failures from the swap
engine were already proper `Error`s carrying a `code` — so the shape of a
rejection depended on how far into the call it got.

Every rejection produced after an argument reaches Rust is now a JS `Error` with
a stable `code`. Input the bindings reject themselves uses `InvalidArgument` and
names the offending argument or field; engine failures keep their own code and
binding-internal failures use `Internal`. Values rejected earlier by
wasm-bindgen's generated ABI glue — for example a `number` supplied where a
declared `bigint` is required — remain native JavaScript errors without an SDK
code. Key and preimage arguments name themselves too, since upstream parsers can
otherwise return messages that do not identify the offending argument.

Callers who compared a rejection as a string (`e === "unknown network: x"`, or a
`typeof e === "string"` branch) must read `e.message`, or branch on `e.code` via
`isKaleidoSwapError`. Callers who already used `isKaleidoSwapError` see strictly
more rejections through it than before. Note that `String(e)` now carries the code
as a name prefix (`InvalidArgument: unknown network: x`), matching how engine
errors have always stringified.

### Fixed — a mistyped argument is reported instead of trapping the module

Passing a non-string where the binding declares `string` trapped with
`RuntimeError: memory access out of bounds`, from a frame containing no Rust. It
reproduces on the published `@kaleidorg/swap-sdk@0.2.0`.

wasm-bindgen marshals a `String` parameter in its generated JS glue, *before* any
Rust code runs: `passStringToWasm0` reads `arg.length` and `arg.charCodeAt` and
hands the result to the wasm allocator. Given a non-string it computed a bogus
length and trapped inside the allocator. Passing arguments in the wrong order was
the ordinary way to reach it, and TypeScript cannot catch that for a plain-JS
caller — so the failure read as memory corruption when nothing was corrupt. The
argument never got as far as the function, which is also why it pre-empted the
error the request object itself would have produced: a malformed request now
rejects with ``missing field `from` ``, the message serde produced all along.

Every exported string parameter is now taken as an unconverted JS value and
checked in Rust, rejecting with ``argument `network` must be a string``. The
consumer-facing parameter declarations remain byte-for-byte unchanged — those
parameters are still declared `string`, and the check is what a plain-JS caller
gets in place of a trap. Internal wasm-bindgen declarations do change but are not
re-exported by the TypeScript SDK.

## [0.2.0] - 2026-08-11

The breaking change and the new binding below each make this `0.2.0` rather than
`0.1.2`, and the claim-amount fix adds a field to a public Rust struct, so the
crate has a compile-level break of its own. Every surface carries a change this
time: the claim-amount fix is in the swap engine, so it reaches the Rust crate
and the Python bindings as much as the WebAssembly build. The Rust crate, Python
distribution, and npm package share one public version, so all three move
together.

### Breaking — TypeScript `init()` accepts a narrower source type

`init` no longer takes wasm-bindgen's `InitInput`. It takes a hand-written
`WasmSource` (`BufferSource | URL | Request | Response | string`) — the same
union minus `WebAssembly.Module`, which TypeScript declares as an *empty*
interface. An empty interface is structurally assignable from any non-nullish
value, so its presence collapsed the union and `init(42)` typechecked. A caller
holding a pre-compiled module now uses the new `initWithModule` export. A
zero-emit type assertion in `src/index.ts` fails the build if the union is ever
widened back, since such a union still *looks* precise.

Callers who passed the object form (`init({ module_or_path: bytes })`) must pass
the bytes, or nothing at all — `init` wraps the argument itself, so the object
form double-wrapped and threw `WebAssembly.instantiate(): Argument 0 must be a
buffer source` at runtime. It typechecked for the same reason `init(42)` did.

### Fixed — Bitcoin claims enforce the amount the swap was created for

Liquid claims already required the swap HTLC output to hold exactly the agreed
amount. Bitcoin claims had no equivalent check: `BtcSwapScript` carried no
expected amount, UTXO selection returned the first output matching the script
pubkey, and the only value test on the claim path was that the output covered the
miner fee.

A counterparty that locked less than agreed therefore still received our
preimage, and we claimed whatever happened to be there. **That is not recoverable
after the fact** — publishing the preimage is what lets the counterparty take our
side of the swap, so a short lockup was paid for at full price. It affected chain
swaps claiming on Bitcoin and reverse swaps paying out to Bitcoin.

- `BtcSwapScript` gains an expected amount, populated from the same response
  fields the Liquid constructors already use: submarine `expectedAmount`, reverse
  `onchainAmount`, and the chain swap's `details` amount. It is a public field on
  a public struct that is not `#[non_exhaustive]`, so Rust callers that build one
  from a struct literal rather than from a swap response must supply it to
  compile.
- `BtcSwapScript::select_utxo` now applies the rule the Liquid one applies to
  claims — match on script pubkey, and on txid when one is supplied; require an
  exact amount; report a `Bitcoin swap amount mismatch` error rather than falling
  through to the first script match. Exact is exact in both directions, so an
  over-funded HTLC is refused as well: a lockup that does not match the swap it
  was created for is not one to spend a preimage against.
- Refunds keep the historical tolerance and recover whatever positive amount
  reached the correctly identified HTLC. No secret is at stake on that path, and
  refusing would strand the funds.

### Fixed — TypeScript `await init()` works in Node

`0.1.1` could not load its own WebAssembly from Node at all, and neither defect
was visible at compile time:

- **The packaged binary was unreachable.** Adding an `exports` map in `0.1.1`
  ended Node's legacy resolution, under which any subpath was fetchable, so
  `require.resolve("@kaleidorg/swap-sdk/vendor/bindings_wasm_bg.wasm")` failed
  with `ERR_PACKAGE_PATH_NOT_EXPORTED` — the path the `0.1.1` README told Node
  consumers to take.
- **The caller was made responsible for loading the SDK's own binary.** Rather
  than re-export `./vendor/*` — promoting a build directory to public API while
  still leaving the caller to resolve, read, and wrap — a `"node"` export
  condition selects a thin `dist/index.node.js` that reads the packaged binary
  itself. `await init()` is now correct in both runtimes, and a `file:` source
  passed explicitly (including the exported `wasmUrl`) is read from disk too
  rather than handed to a `fetch` that rejects it.

The browser entry is unchanged and still references no `node:` builtins, so
bundlers need no configuration — that is why this is a separate entry rather
than a guarded `await import("node:fs")` inside `init`. `"browser"` precedes
`"node"` in the `exports` map: Node never matches `"browser"`, so ordering it
first costs nothing there and keeps an isomorphic bundler that sets both
conditions from pulling `node:fs/promises` into a browser bundle.

`main` and `types` point at the node entry, and a new top-level `"browser"` field
points at the browser one. Both fields are read only by resolvers that skip
`exports` — legacy bundlers, `moduleResolution: node10`, some test runners — and
those are all Node-ish, so leaving `main` on the browser entry aimed the fallback
at the one build that cannot work in the runtime reading it. Browsers never
consult `main`; the pre-`exports` bundlers that do read `"browser"` instead, which
is why this needs both fields rather than a flip.

### Fixed — the npm package smoke test asserts what a consumer writes

The pack smoke test installed the tarball and imported by package name, which
was right, but it asserted `init(await readFile(wasmUrl))` — the workaround
rather than the call a consumer writes. It tested the ceremony instead of
catching it, which is why CI stayed green through both defects above. It now
asserts the zero-argument call, exercises each explicit source form
(`BufferSource`, `file:` URL, pre-compiled module) in its own process because
wasm-bindgen memoizes the instantiated module, and fails if the browser entry
ever grows a `node:` specifier. Verified in both directions: the published
`0.1.1` tarball fails the new assertion; this build passes it.

It also resolves the package through Node's own resolver twice — once with
default conditions, once with `--conditions=browser` added, standing in for an
isomorphic bundler that sets both — and asserts which entry each lands on, so
neither the `exports` map nor its condition order can regress unnoticed.

### Added — cooperative chain-swap claims reach the WebAssembly bindings

The core already supported cooperative chain claims, and the uniffi bindings
already exposed them through `TransactionOptions.chain_claim`, but the
WebAssembly bindings could not reach them: `TxParams` carries `cooperative` as a
bare bool, and the cooperative chain path additionally needs the lockup script it
signs against. So `constructClaim` documented `cooperative: false` as the only
option for chain swaps, and JavaScript consumers were stuck on the script spend —
the more expensive witness.

`SwapScript.constructCooperativeClaim(preimageHex, params, lockupScript,
refundKeysSecretHex)` exposes the MuSig2 keyspend. Both extra arguments are
positional and required rather than squeezed through the serde `params` object:

- **`lockupScript`** — the cooperative path partial-signs a temporary refund
  against the lockup-side script, which `TxParams` cannot carry.
- **`refundKeysSecretHex`** — that temporary refund is signed with the swap's
  **refund** key, not its claim key. A chain swap carries two independent keys
  (`CreateChainRequest` has both `claim_public_key` and `refund_public_key`), so
  defaulting one to the other would be the quiet kind of wrong: the partial
  signature is made under the claim key, the server rejects it, and the caller
  gets a MuSig error rather than "you passed the wrong key." Swaps derived from
  `SwapMasterKey` use one key for both sides and are unaffected either way.

`params.cooperative === false` is rejected rather than silently dropped, since
the previous documentation told chain-claim callers to set exactly that and
`with_chain_claim` forces it true.

`TxParams.cooperative`'s documentation is corrected too: it implied chain swaps
had no cooperative path at all, when refunds always had one — a cooperative
refund is co-signed by the server and spends with no locktime, so it never waited
for the timeout. Only claims were missing.

`constructClaim`'s own note is corrected with it. It told chain-swap callers that
the lockup script and refund key were something the params object "does not yet
carry", which read as the capability being unavailable rather than as living on a
different method. That note is what wasm-bindgen copies into the generated
`.d.ts`, so left alone this release would have shipped types telling consumers the
cooperative chain claim does not exist, from the same package that exposes it. It
now names `constructCooperativeClaim` and describes `constructClaim` as the
script-spend path, matching what the hand-written TypeScript wrapper already said.

### Added — the browser entry is now gated on every pull request

`scripts/smoke-browser-package.mjs` required a tarball path, so it could only run
from a release workflow and no pull request ever loaded the browser entry in a
browser. It now packs a throwaway tarball when given no argument, matching
`smoke-package.mjs`, which makes the new `smoke:browser-package` script
self-contained; `package.yaml` runs it on the same runner image the release build
already uses for it.

`@types/node` is a new dev dependency, for the Node entry point. It is also why
the pack smoke test now greps the browser entry for `node:` specifiers: with Node
types ambient, a stray `node:fs` import in the shared source typechecks cleanly.

### Changed — package documentation

- **The npm and PyPI landing pages no longer describe an unpublished SDK.** Both
  registries carry `0.1.1`, so the Python description drops the "public PyPI
  publishing is not enabled for this release yet" preamble and the
  `pip install ./kaleidorg_swap_sdk-0.1.0-<platform>.whl` instruction in favor of
  `pip install kaleidorg_swap_sdk`. Install commands are no longer
  version-pinned, since a pin baked into a published description is stale the
  moment the next version ships.
- **The npm README documents the package that actually exists.** It predated the
  distribution rename and the RLN removal: it titled itself `@kaleidoswap/sdk`,
  installed `@kaleidoswap/sdk@0.1.0`, and its only usage example imported an
  `RlnClient` the package does not export. It now covers the real
  `@kaleidorg/swap-sdk` surface — `BoltzClient`, `BoltzWsApi`, `SwapScript`,
  `SwapMasterKey`, `isKaleidoSwapError` — and states the maker contract
  `BoltzClient.forNetwork` enforces: `"signet"` and `"regtest"` resolve, while
  `"mainnet"` and `"testnet"` are rejected rather than falling back to a
  third-party maker. Every snippet was executed against the published `0.1.1`
  tarball.
- A registry description cannot be revised in place, so both pages keep serving
  the `0.1.1` text until the next release publishes.
- The npm README now documents `await init()` as the zero-argument call it has
  become, replacing the "Node usage" section that told Node consumers to read
  `wasmUrl` and pass its bytes. The root README's runtime column said the same.
- **The npm package points at the repository it is built from.** `repository`,
  `homepage`, and `bugs` still named `kaleidoswap/kaleidoswap-sdk`, which the
  repository rename to `kaleidoswap/swap-sdk` left serving only a redirect.
  `publishConfig.provenance` is on, and npm checks `repository` against the
  repository the build ran in, so a stale value there is a publish-time risk
  rather than a cosmetic one. (The npm scope is `@kaleidorg`; the GitHub
  organization is `kaleidoswap` — different namespaces, as the 0.1.0 entry on the
  `kaleidorg` rename notes.) Equivalent references elsewhere are corrected in the
  entry below.

### Changed — repository identity and the release checklist

The npm manifest was corrected above; every remaining reference to
`kaleidoswap/kaleidoswap-sdk` is corrected here, so nothing this release ships
points at a name the rename left serving only a redirect.

- **The release SBOM's `documentNamespace` is the one that mattered.** It is a
  paired constant: `assemble_release.py` writes it and `verify_release_bundle.py`
  asserts it byte-for-byte, so the two had to move together or every release
  bundle would fail its own verification. `0.2.0` is the first release whose SBOM
  identifies the repository it was built from.
- The four Rust manifests (`Cargo.toml`, `macros`, `bindings`, `bindings-wasm`),
  the Python project metadata's `Repository` and `Issues` URLs, the git-dependency
  snippets in both READMEs, the Python README's example links, and the `gh`
  invocations throughout `docs/releasing.md` all move to `kaleidoswap/swap-sdk`.
  Historical changelog entries keep the old name: they are a record of what was
  true when written.

The release checklist is no longer written for one version. It was titled
"v0.1.0 activation checklist" with `0.1.0` substituted into every command, which
is the kind of document that is silently wrong by its second use. It now derives
`VERSION` from `release_version.py current` — the same value the release
preflight reads, and one that fails loudly if the six version sources disagree —
and takes `TAG` from it, so the commands are correct for whatever is committed
rather than for whatever was current when the doc was written.

Three statements in that file had also gone stale and are corrected: the
synchronized-version contract no longer claims the internal crates sit at a
specific version, the Rust git-dependency example pins the latest published tag,
and the PyPI section reflects that `kaleidorg-swap-sdk` now holds `0.1.0` and
`0.1.1` rather than being unclaimed.

## [0.1.1] - 2026-08-05

**The first release available on both registries.** There are no library
changes: every published artifact is functionally identical to 0.1.0.

0.1.0 reached PyPI but never reached npm. The release workflow invoked
`npm publish release-artifacts/*.tgz`, and npm reads a bare `a/b` argument as
a GitHub `owner/repo` shorthand rather than a file — so instead of uploading
it tried to clone a repository named after the tarball and exited 128. PyPI
had already published, because `publish-npm` and `publish-pypi` both depend
only on `release-ready` and therefore run concurrently. `0.1.0` is
permanently claimed on PyPI and absent from npm; install `0.1.1` instead.

### Fixed — release engineering

- **`npm publish` is given an explicit file path.** The argument is now
  `./release-artifacts/*.tgz`. npm's package-arg parser only treats an
  argument as a file when it begins with `./`, `../`, `~/`, `/` or a drive
  letter; anything else that looks like `owner/repo` is resolved as a git
  dependency.
- **The release workflow linter rejects a publish argument npm would misread.**
  `release-rehearsal.yaml` deliberately has no publish step, so no rehearsal
  can ever exercise that line — only a real tag reaches it, and by then PyPI
  has shipped. The check therefore lives in `check_release_workflow.py`,
  which runs on every pull request, with a test that reintroduces the exact
  regression.

### Changed — release documentation

- `NPM_PUBLISH_ENABLED` and `PYPI_PUBLISH_ENABLED` are documented as ordinary
  repository variables read at dispatch time, not values fixed in the
  workflow. Reviewers on the `release` environment are the actual gate, admins
  can bypass it, and npm publication cannot be undone.
- The 0.1.0 changelog entry is dated to the day it was released rather than
  the day its notes were written.

## [0.1.0] - 2026-08-05

This release turns the `boltz-rust` fork into the foundation of the **KaleidoSwap
SDK**: it exposes the swap engine through UniFFI and WebAssembly bindings and
renames the crate family accordingly. The Boltz swap engine (scripts, MuSig2,
PSBT construction, key derivation) is kept as-is — it is the valuable,
hard-to-rewrite core we are building on.

### Changed — swaps-only publish surface + KaleidoSwap maker defaults

Phase 0 of the SDK architecture plan: the published SDK is the **swap
protocol only**, pointed at **our** maker.

- **De-Boltz defaults**: `BoltzApiClientV2::default()` / `forNetwork()` now
  resolve to a KaleidoSwap maker and nothing else — **signet** →
  `maker.signet.kaleidoswap.com/v2`, regtest → the local harness. Networks we
  run no maker on **error**: **mainnet** until the mainnet maker is live, and
  **testnet** because signet is our testing network and no testnet3 maker
  exists. No default ever falls back to a third-party endpoint, so it cannot
  hand you a counterparty you did not choose. `boltz.exchange` remains
  reachable by name via an explicit `base_url`; the `BOLTZ_*` constants are
  kept.
- **New `Signet` network / `BitcoinSignet` chain**: the KaleidoSwap maker
  settles on [Mutinynet](https://mutinynet.com), so it needs a chain identity
  distinct from testnet3. Signet and testnet3 share an address encoding, so
  without a separate variant a signet maker paired with testnet3 chain access
  produced no error — just swaps funded and watched on the wrong chain.
  `Network::Signet` now maps to `BitcoinChain::BitcoinSignet` (Esplora default
  `https://esplora.signet.kaleidoswap.com`, KaleidoSwap's own index of the
  maker's chain — note the API is at the root, not under `/api`) and, on the
  Liquid side, to `LiquidTestnet`. Signet is therefore fully first-party: maker
  *and* chain access. Mainnet/testnet3 chain defaults stay public explorers, and
  Liquid has no KaleidoSwap explorer yet.
  `ElectrumBitcoinClient::default` **errors** for signet: Mutinynet publishes
  no public Electrum server, and a vanilla-signet server would silently serve a
  different chain. `parse_network` accepts `"signet"` in the wasm bindings, and
  the TypeScript `Network` union gains `"signet"`.
  **Binding consumers must regenerate**, not just recompile: the new enum
  variants extend the UniFFI wire surface. They are appended, so existing
  variant indices keep their meaning, but a generated module older than the
  library will not know `SIGNET`/`BITCOIN_SIGNET` exists.
- **Identity**: crate/wheel version `0.4.1` → `0.1.0`, KaleidoSwap
  description/authors; npm package renamed `@kaleidoswap/sdk` →
  **`@kaleidorg/swap-sdk`**. Fork provenance stays acknowledged in the README.

### Changed — package identity migrated to `kaleidorg`

Every published surface now shares one identity, at `0.1.0`:

| Surface | Was | Now |
| --- | --- | --- |
| Rust crate | `kaleidoswap-sdk` | `kaleidorg-swap-sdk` |
| Rust lib / Python import | `kaleidoswap_sdk` | `kaleidorg_swap_sdk` |
| Proc-macro crate | `kaleidoswap-sdk-macros` | `kaleidorg-swap-sdk-macros` |
| Python distribution | `kaleidoswap_sdk` | `kaleidorg_swap_sdk` |
| npm package | `@kaleidoswap/sdk` | `@kaleidorg/swap-sdk` |

The native library basename follows (`libkaleidoswap_sdk.*` →
`libkaleidorg_swap_sdk.*`), as does `uniffi.toml`'s `cdylib_name`. The GitHub
repository is **not** renamed, so `repository`/`homepage` URLs are unchanged.

This also **clears the public PyPI blocker**. The old normalized project
`kaleidoswap-sdk` already holds `0.1.0`–`0.5.6`, which is why production PyPI
publishing was hardcoded off; `kaleidorg-swap-sdk` is unclaimed, so `0.1.0` is
publishable under the new name. Publishing stays off by default, but it is now a
configuration decision rather than a technical constraint.

### Breaking — TypeScript `init()` signature

`init(input?)` narrowed from `Parameters<typeof initWasm>[0]` to
`InitInput | Promise<InitInput>`, and now forwards it as
`initWasm({ module_or_path: input })`. This avoids wasm-bindgen's deprecated
positional form, but a caller who already passed the object form
(`init({ module_or_path: url })`) no longer typechecks — pass the URL, `Request`,
`Response`, or bytes directly instead. Callers who pass nothing are unaffected.

Node consumers must now read the new `wasmUrl` export and pass its bytes,
because Node's `fetch` will not load a `file:` URL.

### Changed — registry publishing uses stored API tokens

Publishing authenticates with `NPM_TOKEN` and `PYPI_TOKEN`, held as **`release`
environment secrets**, instead of OIDC trusted publishing. This is a deliberate
reduction in the previous "no long-lived registry credential" property, taken so
a release does not depend on registry-side trusted-publisher bootstrap.

The invariant that replaces it is narrower but still enforced by
`scripts/check_release_workflow.py`:

- only `NPM_TOKEN` and `PYPI_TOKEN` may be referenced — any other secret name is
  rejected;
- a token is only reachable from a job that declares `environment: release`, so
  publishing still requires that environment's review;
- the read-only build and rehearsal workflows may not reference a token at all;
- `username:` is rejected, so authentication cannot silently become basic auth.

`id-token: write` is retained on the **npm** job only. npm generates provenance
from the OIDC token independently of how we authenticate, so it survives the move
to token auth. PyPI's PEP 740 attestations do not: the PyPA action ignores
`attestations: true` whenever a password is set, because attestations require
Trusted Publishing. That input is therefore set explicitly to `false` rather than
left at its `true` default, and the PyPI job requests no OIDC scope — asking for
one would be unused privilege, and claiming attestations we do not produce would
be worse.

The npm job now runs `npm whoami` before publishing. A bad credential fails on a
read-only call rather than part-way through an irreversible publish.

### Added — public PyPI publishing

`PYPI_PUBLISH_ENABLED` becomes a repository variable (default `false`) with real
`publish-pypi` and `verify-pypi` jobs, rather than a hardcoded `"false"`. The
distribution rename cleared the name collision that made this impossible; the
flag still defaults off, so a tag fails closed until it is set deliberately.

### Release engineering

- Reset the synchronized Rust, Python, and TypeScript public release line to
  `0.1.0`.
- Add commands to display, synchronize, and validate every public package
  version and lockfile.
- Validate version consistency in pull-request CI before release automation is
  enabled.
- Document the public PyPI name/version collision that the `kaleidorg` rename
  resolved, and keep production PyPI off by default until deliberately enabled.
- Package Python bindings with Maturin/UniFFI as platform-tagged native wheels
  instead of embedding native libraries in a universal Hatch wheel.
- Include complete Python distribution metadata, license, and classifiers.
- Harden the npm package manifest and contents, document the browser-first
  runtime contract, and add a clean-consumer WASM initialization smoke test.
- Add pull-request packaging CI for five native Python wheel targets, source
  reconstruction from the sdist, and clean artifact installation.
- Add locked TypeScript lint, formatting, unit-test, build, audit, tarball
  inspection, and consumer-install checks.
- Commit the platform-independent UniFFI Python glue fallback and reject
  generated drift in CI.
- Coordinate tag releases through one immutable bundle containing five native
  Python wheels, one source distribution, and one npm tarball, plus checksums,
  a release manifest, and an SPDX artifact SBOM.
- Publish npm and PyPI artifacts behind the protected
  `release` environment; see the token note above for how they authenticate.
- Exercise the exact production artifact graph in a read-only rehearsal,
  including clean Node and Firefox consumers and deliberate preflight, npm, and
  wheel-inventory failures.
- Download enabled registry packages after publication, require their bytes and
  inventories to match the sealed release manifest, and repeat clean-consumer
  smoke tests before publishing the final GitHub release.

### Added — WebAssembly / TypeScript bindings (`bindings-wasm` + `typescript-sdk`)

Browser-facing SDK, mirroring the Python surface for the web.

- **Separate `bindings-wasm` crate (wasm-bindgen).** UniFFI does not target
  browsers, so the web path uses `wasm-bindgen` in its own crate (it cannot
  cleanly share the UniFFI `bindings` crate — different export mechanisms,
  different runtimes). Exposes the swap
  key-management surface (`WasmSwapMasterKey`: BIP85 derivation, per-swap keys,
  deterministic preimages), `BoltzClient` (the Boltz swap API: pairs/fees,
  create submarine/reverse/chain swaps, status lookups, quotes, swap-restore),
  the client-side transaction surface (`SwapScript`: reconstruct submarine/
  reverse/chain scripts and build claim/refund txs; `BtcLikeTransaction`:
  hex/txid/broadcast), and the WebSocket swap-status stream (`BoltzWsApi` +
  `BoltzWsUpdates`). Because wasm-bindgen async methods can't hold
  `&ExportedType` borrows across the await, `constructClaim`/`constructRefund`/
  `broadcast` take primitives + a params object and rebuild the chain/boltz
  clients internally; `runWsLoop` is a sync method returning a Promise (clones
  the inner `Arc`) so the never-resolving loop doesn't hold a `&self` borrow that
  would block other calls on the object.
- **JS-object boundary via `serde-wasm-bindgen`** — swap values cross to JS as
  plain objects (typed `any` at the raw wasm layer), typed on the TS side by the
  hand-written interfaces. Async methods map to JS Promises.
- **`typescript-sdk`.**
  - `src/index.ts` — a hand-written typed wrapper that restores the domain types
    onto the wasm client's `any` boundary (`SwapScript`, `SwapMasterKey`), so TS
    callers get a fully-typed API. `tsc --noEmit` passes.
- **Build (`make wasm-pack-build`).** `wasm-pack`
  emits the JS package + `.d.ts` under `bindings-wasm/pkg/`. The secp256k1 C is
  cross-compiled to wasm via a wasm-capable clang; `CLANG_PREFIX` now prefers the
  versioned `llvm@21` keg and falls back to unversioned `llvm`.

Remaining typing note: the Boltz swap DTOs, `SwapStatus`, and `TxParams` have no
OpenAPI spec, so `BoltzClient` payloads, WS `next()` results, and
`constructClaim/Refund` params are typed `any` in the raw wasm `.d.ts` (the TS
SDK adds a hand-written `TxParams` interface; fully typed Boltz DTOs would need a
schema-generation step such as schemars).

### Changed — CI & docs

- **CI triggers fixed**: workflows ran on pushes to `master`, which doesn't exist
  (default branch is `trunk`) — no CI had ever run on this repository. Push
  triggers now target `trunk`; the `build-as-wasm-dependency` job's
  `cargo add boltz-client` updated to the renamed `kaleidoswap-sdk`.
- **Python formatting gate**: `make check-python` (run by the lint workflow) was
  failing on `tests/bindings/chain.py`; reformatted.
- **README rewritten** for the KaleidoSwap SDK: repository structure and
  bindings overview; the Boltz-protocol swap-engine documentation is
  kept (still accurate) under its own section, with fork provenance and upstream
  acknowledgment preserved. `bindings/` READMEs and the Python package metadata
  (description, URLs) updated from Boltz to KaleidoSwap.

### Changed — crate rename `boltz-client` → `kaleidoswap-sdk`

Mechanical, non-functional rename of the crate identity:

- Root crate/lib `boltz-client`/`boltz_client` → `kaleidoswap-sdk`/`kaleidoswap_sdk`.
- Proc-macro crate `boltz-client-macros` → `kaleidoswap-sdk-macros`.
- Bindings lib + `cdylib_name`, Python package/module, and native lib basename
  (`libboltz_client.*` → `libkaleidoswap_sdk.*`) all follow.
- The Boltz *protocol* surface is intentionally untouched: the `boltz` module,
  `BoltzApiClientV2`, and the `boltz.exchange` URLs remain (repointing those to
  the KaleidoSwap maker is a separate, functional change). The
  `SwapTransactionParams` Boltz-client field is named `boltz_api` — the mechanical
  token sweep had briefly caught it; it's restored to a protocol-accurate name.

### Fixed

- **`macros` dependency now resolves by `path`.** [0.4.0] moved `macros` to the
  published `boltz-client-macros` on crates.io (no path). The renamed
  `kaleidoswap-sdk-macros` is not published, so the root dependency now points at
  the local `macros/` member (`path = "macros"`), making the workspace
  self-contained.

Addressing PR review (Codex):

- **Wasm `BoltzClient` validates create-swap responses.** `createSubmarineSwap`/
  `createReverseSwap`/`createChainSwap` now run the same `validate(...)` checks as
  the native bindings (they take a `network` arg for this), so a mismatched lockup
  address/tree is rejected before the caller funds it.
- **Python call sites use the `boltz_api` keyword.** The examples/binding tests
  still passed `kaleidoswap_sdk=` after the field rename; updated to `boltz_api=`.
- **The TS package bundles the wasm output** (`typescript-sdk/vendor/`, populated
  by `make wasm-pack-build`) and imports it via an in-package path, so a published
  `@kaleidoswap/sdk` resolves without escaping the package.
- Chain-swap **cooperative** claims over wasm require `cooperative: false`
  (documented on `TxParams`); the cooperative chain path needs lockup-script +
  refund-key options the wasm params object does not yet carry.

Second review round:

- **Invoice-form reverse swaps are validated too.** The previous fix only
  validated when `preimage_hash` was set; the invoice form (`preimage_hash`
  unset) skipped it. `createReverseSwap` now derives the payment hash from the
  invoice (`Preimage::from_invoice_str`) and always validates, erroring rather
  than returning an unvalidated response.
- **Vendored wasm imports use the `.js` extension.** As native ESM, the emitted
  `dist/index.js` keeps the relative specifier verbatim; `../vendor/bindings_wasm`
  is now `../vendor/bindings_wasm.js` so browser/Node ESM loaders resolve it
  without a bundler.

- **64-bit integers cross the wasm boundary as BigInt (lossless).** The wasm
  `to_js` serializer now uses `serialize_large_number_types_as_bigints`, so u64
  amounts up to u64::MAX are never rounded through an
  f64 — matching wasm-bindgen's own u64 ↔ `bigint` mapping in direct signatures
  and the convention of modern JS crypto libraries (ethers v6 / viem).
  Uniform rule: **every 64-bit integer field is `bigint` in JS.**
  - New `toJson` helper exported from the TS SDK (`JSON.stringify` throws on
    BigInt; the helper encodes bigints as decimal strings).
  - Requests accept `bigint` per the types; the boundary deserializer lifts both
    Number and BigInt. Python/native are unaffected (that path was already exact:
    serde_json prints u64 losslessly and Python ints are arbitrary-precision).

L-BTC / magic-routing round:

- **Explicit L-BTC HTLCs are accepted *and* spendable.** `validate_currency` no
  longer requires a blinding key for L-BTC, since KaleidoSwap Maker creates
  explicit L-BTC HTLCs and correctly omits `blindingKey`. The legacy
  single-input claim/refund builders were relaxed in the same change: they now
  source their funding secrets from the shared `unblind_swap_output` instead of
  demanding a blinding secret, so an explicit HTLC can actually be claimed or
  refunded. Without this the SDK would have accepted a swap it could not
  finish — a submarine user could fund a lockup and then be unable to build the
  timeout refund. The payout destination may now also be explicit. The one
  pairing that cannot work, and is rejected up front, is a confidential HTLC
  swept to an explicit destination: its input blinding factors would have no
  blinded output to balance against.
- **Caller-funded Liquid spends pin the payout address to the swap's chain.**
  `prepare_liquid_claim`/`prepare_liquid_refund` now parse `output_address` with
  the client's `LiquidChain` before any lookup or broadcast. `Address::from_str`
  alone accepts another network's encoding, so a wrong-network or mistyped
  address previously surfaced only after the hold invoice had been paid.
- **`parse_bip21` no longer panics, and is stricter (behavior change).** It
  previously indexed into split results and would panic on a URI with no `?` or
  a parameter with no `=` — a latent DoS on maker-controlled input. It now
  returns errors instead, and additionally rejects duplicate `amount`/`assetid`
  parameters, empty parameter values, and more than one query separator. This is
  an observable API change for a `pub` function: URIs that previously panicked
  or silently parsed now return `Error::Generic`.
- **Magic routing validates the whole destination, not just the asset.**
  `check_for_mrh` now checks the BIP21 scheme against the swap's chain, requires
  the address to be canonical and to belong to that chain, pins the policy asset
  per network, and rejects a zero amount. Bitcoin chains are covered too — the
  previous `_ => ()` arm meant a `liquidnetwork:` URI could be returned as the
  destination for a Bitcoin payment. Liquid regtest accepts both
  `liquidnetwork` and `liquidtestnet`, since Boltz and KaleidoSwap Maker
  disagree on the scheme for Elements regtest; the address params and policy
  asset still pin the chain.

### Dependencies

- New crate `bindings-wasm`: `wasm-bindgen`, `wasm-bindgen-futures`,
  `serde-wasm-bindgen`, `js-sys`.
- TypeScript package: `typescript` (dev).
- Tooling: `wasm-pack` + `llvm@21` (wasm build).

### Breaking

- The crate is now `kaleidoswap-sdk` (lib `kaleidoswap_sdk`); all
  `use boltz_client::…` imports become `use kaleidoswap_sdk::…`. The proc-macro
  crate is `kaleidoswap-sdk-macros`. The Python module is `kaleidoswap_sdk`.

## Before KaleidoSwap SDK 0.1.0

KaleidoSwap SDK is derived from
[`boltz-rust`](https://github.com/SatoshiPortal/boltz-rust). The inherited
upstream release history is preserved in
[`CHANGELOG.upstream.md`](CHANGELOG.upstream.md). Those versions belong to
`boltz-client`; they are not KaleidoSwap SDK releases.
