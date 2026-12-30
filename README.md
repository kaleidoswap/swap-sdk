# kaleidoswap

**KaleidoSwap swap SDK** — client-side atomic swaps (Boltz protocol) across
Bitcoin, Lightning, and Liquid, for Rust, Python, the browser, and React
Native.

The published surface is **swaps-only**: quote/create/watch a swap against the
KaleidoSwap maker, derive per-swap keys and preimages, and build the claim /
refund transactions client-side. Any Boltz-`/v2`-compatible endpoint works via
an explicit base URL. Endpoint support varies by maker and binding; see the
[maker/upstream compatibility matrix](docs/compatibility.md) for submarine
co-signing, public raw broadcast and BOLT12 routes.

## Quickstart: `KaleidoSwap`

Most integrations want the high-level `KaleidoSwap`: you name what you pay and
what you receive, and the SDK prices the route, creates the swap, and follows
it to the end, claiming or refunding on its own. The store and the signer are
yours; the SDK holds no key material and never funds anything on your behalf.

```rust
use std::sync::Arc;

use kaleidoswap::kaleidoswap::{
    Amount, Asset, FileStore, KaleidoSwap, KaleidoSwapOptions, MnemonicSigner, QuoteRequest,
    StartOptions,
};
use kaleidoswap::network::Network;

async fn run(mnemonic: &str, liquid_address: String) -> anyhow::Result<()> {
    let network = Network::Signet;
    let kaleido = KaleidoSwap::new(KaleidoSwapOptions {
        network,
        store: Arc::new(FileStore::new("swaps")),
        signer: Arc::new(MnemonicSigner::from_swap_mnemonic(mnemonic, None, network)?),
        maker_url: None,
        api_key: None, // a partner sets its public `kld_` key here
        bitcoin_esplora_url: None,
        liquid_esplora_url: None,
        poll_interval: None,
        fee_sat_per_vb: None,
        fee_policy: None,
        quote_ttl: None,
        maker_timeout: None,
        reverse_timeout_headroom: None,
    })?;

    // At startup: finish or refund whatever a previous run left in the store,
    // and follow what is still in flight.
    let report = kaleido.resume().await?;
    for swap in &report.resumed {
        swap.settled().await?;
    }

    // Quote, start, follow.
    let quote = kaleido
        .quote(QuoteRequest {
            pay: Asset::BtcLightning,
            receive: Asset::BtcLiquid,
            amount: Amount::Pay(50_000),
        })
        .await?
        .quote()
        .map_err(|refusal| anyhow::anyhow!("{:?}: {}", refusal.reason, refusal.message))?;
    let swap = kaleido
        .start(
            &quote,
            StartOptions {
                destination: Some(liquid_address),
                refund_address: None,
            },
        )
        .await?;
    println!("pay {}", swap.action().invoice.unwrap_or_default());
    swap.watch(|phase| println!("{}", phase.as_str())).await?;
    Ok(())
}
```

Runnable versions: [`examples/simple/`](examples/README.md). The same flow in
[Python](packages/python/README.md), [TypeScript](packages/typescript/README.md) and
[React Native](packages/react-native/README.md#quickstart-kaleidoswap).

### Routes

`KaleidoSwap` serves Lightning ↔ on-chain BTC and Lightning ↔ L-BTC. Every
other route is a `PairUnavailable` refusal whose message names the engine call
to use instead. The engine is the same Rust code under every binding: the
cells name where a binding reaches it.

| Route | `KaleidoSwap` | Rust | Python | TypeScript | React Native |
| --- | --- | --- | --- | --- | --- |
| Submarine / reverse, BTC (Lightning ↔ on-chain) | Yes | Yes | Yes | Yes | Yes |
| Submarine / reverse, L-BTC (Lightning ↔ Liquid) | Yes | Yes | Yes | Yes | Yes |
| Chain swap, BTC ↔ L-BTC | No | `post_chain_req` | `create_chain_swap` | `createChainSwap` | `createChainSwap` |
| L-USDT (Liquid) | No | Engine, caller-funded Liquid spend | Engine | Engine | Engine |
| RGB (on-chain) | No | Engine, with your rgb-lib wallet | Engine, with your rgb-lib wallet | Engine, with your rgb-lib wallet | Engine, with your rgb-lib wallet |
| Arkade | No | Corridor quote only | Corridor quote only | Corridor quote, and the `kaleidoswap/arkade` venue | Corridor quote, and `kaleidoswap-react-native/arkade` |

The Arkade venue is the part that funds and claims on an Ark wallet; it is
TypeScript over `@arkade-os/sdk`, so it exists only where that runs.
RGB over Lightning is served by the maker's market API through an RGB Lightning
node, not by this SDK, and Spark is not settled here.

### Networks

| `Network` | Default maker | Bitcoin chain access |
| --- | --- | --- |
| `Signet` | KaleidoSwap — `maker.signet.kaleidoswap.com/v2` | KaleidoSwap — `esplora.mutinynet.kaleidoswap.com` (Mutinynet) |
| `Regtest` | local harness — `localhost:9001/v2` | `BitcoinRegtest` → local |
| `Testnet` | **errors** — no KaleidoSwap testnet3 maker; use `Signet` | Blockstream — `blockstream.info/testnet/api` |
| `Mainnet` | **errors** — no mainnet maker yet | Blockstream — `blockstream.info/api` |

`BoltzApiClientV2::default` only ever returns a KaleidoSwap maker. On a network
we run no maker on it errors instead of falling back to a third party, so a
default can never put your swap in front of a counterparty you did not choose.
Other makers stay reachable by name — pass an explicit base URL to
`BoltzApiClientV2::new` (`BOLTZ_TESTNET_URL_V2` / `BOLTZ_MAINNET_URL_V2` for
Boltz). **Signet is our testing network**, and on it both defaults — maker and
chain access — are KaleidoSwap infrastructure. Mainnet and testnet3 chain
defaults remain public explorers, which is only reachable once you have named a
third-party maker explicitly anyway; pass your own URL to
`EsploraBitcoinClient::new` to avoid them. Liquid chain access has no KaleidoSwap
explorer yet and defaults to Blockstream.

The KaleidoSwap maker settles on **Mutinynet**, a custom signet. Signet and
testnet3 share an address encoding, so mixing a signet maker with testnet3
chain access fails *silently* rather than erroring — always keep the `Network`
and the chain client on the same row. Mutinynet has no public Electrum server,
so `ElectrumBitcoinClient::default` errors for signet; use Esplora, or pass your
own Electrum URL to `ElectrumBitcoinClient::new`.

The crate is a fork of [boltz-rust](https://github.com/SatoshiPortal/boltz-rust):
the battle-tested swap engine (taproot swap scripts, MuSig2 cooperative signing,
claim/refund transaction construction, BIP85 key derivation) is kept intact, and
the KaleidoSwap layers are built on top of it.

## Arkade Intents corridor (`arkade:BTC <-> lightning:BTC`)

Bitcoin on Arkade (`ARKD` in the maker's catalogue) is not a Boltz-shaped
route. The maker serves it as an RFQ over `POST /v1/swap` and
`GET /v1/rfq/{id}`, beside its `/v2` surface, and this SDK speaks that wire from
`kaleidoswap::corridor` on the same client:

```rust
use kaleidoswap::corridor::{new_rfq_id, LightningSendRequest, RfqAnswer};

let answer = client
    .quote_lightning_send(&LightningSendRequest {
        rfq_id: new_rfq_id(),
        invoice,                 // the BOLT11 you want paid
        refund_address,          // your own Ark address
        client_refund_pubkey,    // your x-only key, hex
    })
    .await?;
match answer {
    RfqAnswer::Quote(quote) => {
        quote.assert_fundable(now)?;   // 90-minute headroom before the refund deadline
        // Derive the covenant from the quote's binding fields, compare it against
        // quote.profile.lockup_address, then fund quote.from_amount sats there.
    }
    RfqAnswer::Refusal(refusal) => eprintln!("refused: {:?}", refusal.reason),
}
```

A refusal is the maker's answer, not an error — it comes back as a value. The
same surface is `SwapClient.quote_lightning_send(...)` in Python and
`new IntentsCorridor(client).quoteLightningSend(...)` in TypeScript.

Discover the maker's advertised markets with `client.corridor_card().await?`
in Rust, `await client.corridor_card()` in Python, or
`await new IntentsCorridor(client).card()` in TypeScript (also exposed as
`client.corridorCard()`). The method requests `GET /v1/card` beside the client's
`/v2` base, preserving any deployment path prefix and client authentication.
It returns the maker's card (signature not verified), with amount limits kept
as decimal strings,
or `None`/`null` for HTTP 404 (unavailable or withdrawn). Other HTTP, transport
and malformed-response failures remain errors. Fetching the card does not
verify its signature or establish trust in its advertised discovery key.
Only schema v0 is accepted. Use `corridor_card_raw()` / `cardRaw()` to preserve
unknown fields for verification; see the TypeScript README for the signing
preimage and lossless-processing requirements.

What this half does **not** do is touch Arkade: funding a send lockup or
claiming a receive lockup needs an Ark wallet, which is the
`kaleidoswap/arkade` venue's job (TypeScript, on `@arkade-os/sdk`).
Build that venue's transport from the same maker URL with
`kaleidoswapHttpTransport("https://maker.signet.kaleidoswap.com/v2")`.

## High-level API: `KaleidoSwap`

For a swap rather than a protocol. `quote` prices a route, `start` creates the
swap and returns what to pay or fund, and the swap follows itself to the end;
`resume` finishes or refunds whatever a previous run left in the store. The
store and the signer are yours: the SDK holds no key material and never
funds anything on your behalf.

The [quickstart](#quickstart-kaleidoswap) above is the whole flow.

Both sides are yours to name, each an `Asset`: what it is and where it lives
(`BtcLightning`, `BtcOnchain`, `BtcLiquid`, `UsdtLiquid`, `BtcArkade`,
`BtcSpark`, `RgbOnchain { contract_id }`, `RgbLightning { contract_id }`,
`SparkToken { token_id }`; on the wire `lightning:BTC`, `bitcoin:rgb:…`). The
protocol follows from the two sides and is reported on the quote, never
inferred from an address. The amount says what it fixes: `Amount::Pay`,
`Amount::Receive`, or `Amount::Invoice` for a swap to Lightning. Routes this
layer does not create swaps for yet (chain swaps, L-USDT, RGB, Arkade, Spark)
are a `Refusal` whose message names where they live.

The same surface is `KaleidoSwap` in Python and React Native (the store and
signer are classes you subclass) and `createKaleidoSwap` in TypeScript (plain
objects). Every binding's examples come in two folders: `simple/` for this
surface and `advanced/` for the engine underneath, with the same examples under
the same names: [Rust](examples/README.md),
[Python](packages/python/examples/README.md),
[TypeScript](packages/typescript/examples/README.md) and
[React Native](packages/react-native/examples/README.md).
Each binding's README documents this surface in its own syntax:
[Python](packages/python/README.md#high-level-api-kaleidoswap),
[TypeScript](packages/typescript/README.md#high-level-api-createkaleidoswap) and
[React Native](packages/react-native/README.md#high-level-api-kaleidoswap). In Python:

```python
answer = await kaleido.quote(sdk.QuoteRequest(
    pay=sdk.Asset.BTC_ONCHAIN(),
    receive=sdk.Asset.BTC_LIGHTNING(),
    amount=sdk.Amount.INVOICE(invoice),
))
```

## Partner attribution and the partner fee

A partner organization can have the swaps it originates attributed to it, so the
volume and fees it drives show up in its own statistics, and can add its own
fee on top of the maker's price. Both come from one key. Without a key, every
client here behaves exactly as before: public price, unattributed swaps.

### The `kld_` key is public: ship it as a build constant

The key comes from the KaleidoSwap partner panel: a `kld_test_…` key for signet
and staging, `kld_live_…` for mainnet and production. It is a **public partner
identifier**, not a secret. Build it into the app — a web page, a Web, shared or
service worker, a browser extension, a mobile or desktop app, or a server —
and commit it with the rest of the configuration. A key:

- attributes the swap to the partner;
- carries the partner's fee, set on the key in the partner panel, which the
  maker adds on top of its own price;
- never gives a lower price, higher limits or a rate-limit budget of its own,
  so anyone who copies it out of the app gains nothing.

The partner fee comes only from the key. There is no per-request fee field, and
the SDK sends no Boltz `extraFees`.

```rust
use kaleidoswap::partner::{ApiKey, KaleidoMakerClient, KaleidoMakerClientOptions};

const KALEIDOSWAP_PARTNER_KEY: &str = "kld_live_…";

let client = KaleidoMakerClient::new(KaleidoMakerClientOptions {
    maker_url: "https://maker.signet.kaleidoswap.com/v2".to_string(),
    api_key: KALEIDOSWAP_PARTNER_KEY.parse::<ApiKey>()?,
    timeout: None,
})?;
```

```python
KALEIDOSWAP_PARTNER_KEY = "kld_live_…"

client = kaleidoswap.SwapClient.kaleido_maker(
    "https://maker.signet.kaleidoswap.com/v2", KALEIDOSWAP_PARTNER_KEY, None
)
```

```ts
import { createKaleidoMakerClient } from "kaleidoswap";

const KALEIDOSWAP_PARTNER_KEY = "kld_live_…";

const client = createKaleidoMakerClient({
  makerUrl: "https://maker.signet.kaleidoswap.com/v2",
  apiKey: KALEIDOSWAP_PARTNER_KEY,
});
```

Every maker route is available on the result — it is the ordinary client plus
a key, not a second API. The high-level `KaleidoSwap` takes the same key as its
`api_key` / `apiKey` option, and the TypeScript `PayThroughClient` as `apiKey`.

### Send the key on prices and creates alike

The clients send the key on every request to the configured maker: the pair
cards (`/pairs`) and quotes as well as the creates. A keyed pair card's
`fees.percentage` already includes the partner fee, and its `pairHash` covers
it, so amounts computed from an anonymous card would not match a keyed create.
Compute amounts from `percentage` as before; the partner's part is shown
separately:

| Where | The partner fee line |
|---|---|
| Pair cards | `fees.partnerPercentage` (Rust `partner_percentage`), the partner's part of `percentage`; absent for anonymous callers |
| Submarine pair cards | `fees.hopPartnerPercentage` (Rust `hop_partner_percentage`), what replaces `partnerPercentage` when the swap pays the invoice of a reverse swap created on the same maker with the same key; absent when the maker publishes no such rate |
| `KaleidoSwap` quotes | `fees.partner`, next to `fees.maker` and `fees.miner`; `fromAmount − toAmount = maker + partner + miner` |
| Pay-through creates | `fees.partner`, next to `fees.swap`; `0` without a partner fee |

### What the maker answered

A key the maker does not recognise — unknown, revoked, or for the other
environment — is not an error. The maker answers with the public price, creates
the swap unattributed, and says so in `X-Kaleido-Attribution: none`, so an app
with a rotated key keeps swapping. The SDK returns that answer as data:
`last_attribution()` on the Rust, Python and React Native clients and on
`KaleidoSwap`, `lastAttribution` on the TypeScript clients, and `attribution`
on a pay-through create. `"api_key"` means the maker priced or stored the
request for the key's partner. In a browser the maker's edge must expose the
header for it to be readable. The last-attribution getters describe the latest
response seen by the client. Concurrent calls share that value. For a specific
pay-through create, read the attribution on its returned result.

The key authorizes nothing: no claim, no refund, no fund movement and no panel
access. The per-swap `swapAuth` credential the maker returns on create is what
authorizes the outcome of a specific swap, and the two stay separate.

**Transport.** The key travels as `Authorization: Bearer …`. It is bound to the
maker URL it was configured with and is never attached to a request addressed
anywhere else — not Esplora, not a second maker. That URL must be `https`
unless it is a loopback address, since over plain HTTP anything on the path
could strip or replace the key, and it may not carry userinfo —
`https://user:pw@host/v2` becomes an `Authorization: Basic …` of its own that
would displace the key and leave the swap unattributed. Redirects are declined
on both native constructors and in the browser, where the SDK issues every
maker `fetch` itself with `redirect: "error"`. A value that cannot be a key is
rejected locally.


## Repository structure

| Path | What it is |
|---|---|
| `src/` | The swap engine (Boltz protocol): scripts, MuSig2, tx construction, key/preimage derivation, Esplora/Electrum chain access |
| `bindings/` | [UniFFI](https://mozilla.github.io/uniffi-rs/) crate that Python, React Native and any other native target are generated from |
| `bindings-wasm/` | wasm-bindgen bindings for the browser — same swap surface, 64-bit integers cross as `BigInt` |
| `packages/python/` | Python package (`kaleidoswap`): the generated UniFFI module plus its packaging |
| `packages/typescript/` | TypeScript SDK (`kaleidoswap`) wrapping the wasm package with hand-written types |
| `packages/react-native/` | React Native SDK (`kaleidoswap-react-native`) — a turbo module over the UniFFI crate, because Hermes has no `WebAssembly` |
| `macros/` | Proc-macros (wasm-compatible `async_trait`, cross-target `test_all`) |
| `examples/` | Rust examples, plus manual probes in `examples/probes/`; each package has the same `simple/` and `advanced/` set |
| `regtest/` | Local test stacks: the Boltz one, and the RGB harness in `regtest/rgb/` |
| `scripts/` | Release tooling in `release/`, parity and compatibility checks in `checks/` |

## Installation and supported runtimes

| Surface | Install | Supported runtime |
|---|---|---|
| Rust | `kaleidoswap = { git = "https://github.com/kaleidoswap/swap-sdk", tag = "<release tag>" }` | The toolchain in `rust-toolchain.toml`, native and `wasm32-unknown-unknown` |
| Python | `pip install kaleidoswap` | Python 3.10+; wheels for Linux x86_64/aarch64, macOS x86_64/arm64, Windows x86_64, sdist elsewhere |
| TypeScript | `npm install kaleidoswap` | Browsers and Node 22+; `await init()` takes no argument in either |
| React Native | `npm install kaleidoswap-react-native` | iOS and Android, new architecture; a bare or prebuilt app, not Expo Go |

Both registries are live: `kaleidoswap` on PyPI (platform wheels plus an
sdist) and `kaleidoswap` on npm. Releases and their tags are on the
[releases page](https://github.com/kaleidoswap/swap-sdk/releases); the
changelog names what each one carries. The Rust crate is not published to
crates.io — depend on it by tag.

The distribution rename to `kaleidoswap` is what cleared the public PyPI
collision that blocked the previous name (`kaleidoswap-sdk`, whose normalized
project already holds `0.1.0`-`0.5.6`). Publishing per tag is still gated on
`PYPI_PUBLISH_ENABLED` and `NPM_PUBLISH_ENABLED`, so read both before you tag.
See [the release guide](docs/releasing.md#release-architecture) for how the
publisher flags work and [artifact
sources](docs/releasing.md#python-registry).

## Generated sources

```bash
make generate-python-bindings  # platform-independent UniFFI Python glue fallback
make check-generated           # regenerate from pinned inputs and reject drift
make generate-swap-types       # serde-derived WASM/TypeScript swap DTOs
make check-swap-types           # reject DTO declaration drift
```

The generated fallback is committed. Pull-request CI regenerates it solely from
repository-pinned tool inputs and rejects any drift.

The six swap create/status/restore methods use public TypeScript DTOs generated
from the Rust types with pinned `ts-rs`. Their declarations are embedded in the
WASM package, so Node, browser and raw WASM consumers share the same signatures.
See [the TypeScript guide](packages/typescript/README.md#swap-dto-generation-and-maker-schema-checks)
for maker schema compatibility checks and snapshot updates.

## Rebuild scripts after swap recovery

`SwapScript.fromRestored(entry, ourPubkeyHex, network, side?)` accepts an entry
returned by `SwapClient.swapRestore()` or `SwapMasterKey.restore()` directly.
Use the swap key at the selected details' `keyIndex`: refund details for a
submarine swap, claim details for a reverse swap. For chain swaps, pass
`"lockup"` or `"claim"` explicitly and derive the corresponding key.

```ts
const [entry] = await master.restore(client);
const refundKey = master.deriveSwapKey(BigInt(entry.refundDetails.keyIndex));
const submarine = SwapScript.fromRestored(entry, refundKey.publicKey, "signet");

// For a chain swap, select each side and its own key separately.
const claimKey = master.deriveSwapKey(BigInt(chainEntry.claimDetails.keyIndex));
const claim = SwapScript.fromRestored(
  chainEntry,
  claimKey.publicKey,
  "signet",
  "claim",
);
```

This reconstructs and validates the canonical script tree, keys, timeout,
network and lockup address without inventing create-response fields. It
preserves the expected on-chain amount and Liquid blinding key. It performs
no network requests and neither claims nor refunds automatically. Restore
claim details must include `amount`; refund details may omit it, because refunds
recover the positive amount actually locked. Refund hashlock validation prefers
the maker's `preimageHash` and otherwise supports BOLT11 or BOLT12 invoices.

BTC and L-BTC sides are supported for all three swap kinds, including explicit
and confidential Liquid addresses. The current restore wire contract omits
RGB allocation data and Liquid token asset/fee-asset context, so USDT-RGB,
L-USDT and Arkade sides are rejected explicitly. Persist their original
validated create responses and wallet context until the maker supplies that
recovery metadata. Restore also does not recover the maker's `swapAuth`
credential; use the separate signed credential recovery flow before a
cooperative claim or refund that requires it.

Native bindings expose the same core constructor as
`SwapScript.from_restored(network, restored_swap, our_pubkey, side)`.

## Bindings

- **Python (UniFFI):** see [`bindings/`](bindings/README.md). Build with
  `cd bindings && make build-debug`; examples in `packages/python/examples/simple/` and `advanced/`.
- **Browser/TypeScript (wasm):** `make wasm-pack-build` builds the wasm package
  and vendors it into `packages/typescript/`. See `packages/typescript/src/index.ts` for
  the typed surface (`SwapClient`, `SwapScript`, `SwapMasterKey`,
  `SwapWsApi`).
- **React Native (UniFFI):** see
  [`packages/react-native/`](packages/react-native/README.md). `make rn-build`
  cross-compiles the bindings crate for iOS and Android and regenerates the
  turbo module. The Arkade venue is not part of the native module — it stays
  TypeScript and is re-exported from `kaleidoswap/arkade` by the package's
  `/arkade` entry.

  Published with every release beside the browser package: the release
  pipeline seals both npm tarballs in one bundle and attaches the compiled
  iOS and Android archives to the GitHub release, where the package's
  `postinstall` fetches them and accepts each only at the SHA-256 recorded in
  the manifest that shipped inside the tarball. The pipeline ends by
  installing the published version into a clean project with scripts enabled,
  so a release is not green until that install has produced the libraries.

`make check-binding-parity` fails when the wasm binding exposes a capability
the UniFFI binding does not, so the native surface cannot fall behind the
browser one unnoticed.

Pull-request packaging CI builds and clean-installs Python wheels for Linux
x86_64/aarch64, macOS x86_64/arm64, and Windows x86_64. It also reconstructs
the native package from the Python sdist and installs the packed npm tarball in
an isolated Node consumer.

## Releases

[`VERSIONING.md`](VERSIONING.md) states what a consumer can rely on between
releases — what `0.x` means here, how a breaking change is announced, and what
`1.0` is gated on. This section is how a release is cut.

All public SDK surfaces share one stable `X.Y.Z` version. A release candidate
starts only when a strict `vX.Y.Z` tag points to a commit reachable from
`trunk`, and the tag must match the Rust, Python, and TypeScript manifests and
lockfiles. `make validate-release-version TAG=vX.Y.Z` validates that contract.

The tag workflow builds five native Python wheels, one source distribution,
and one npm tarball. Those files are uploaded once, then a common
`release-ready` gate downloads and inspects the exact bytes, verifies the
cross-platform inventory and package metadata, performs clean-install smoke
tests, and generates `SHA256SUMS`, `release-manifest.json`, and an SPDX 2.3
artifact manifest. Only that validated bundle may cross a publication boundary.
Per-tag concurrency and immutable, attempt-specific workflow artifacts prevent
parallel or resumed runs from silently mixing outputs. An existing GitHub
release is never overwritten.

Registry publishing authenticates with API tokens stored as `release`
environment secrets (`NPM_TOKEN`, `PYPI_TOKEN`), so every publisher runs behind
that environment's required review; a token is unreachable from any other job,
and the read-only build and rehearsal graph may not reference one at all.
The npm job keeps job-scoped `id-token: write` so it can still emit provenance,
which npm generates from the OIDC token independently of how we authenticate.
PyPI gets no OIDC scope: PEP 740 attestations only work via Trusted Publishing,
so under token auth they are unavailable and requesting the scope would be unused
privilege. A
production tag requires npm publishing to be explicitly enabled; PyPI is
independently gated. Every enabled registry package is downloaded again,
hash-matched to the sealed manifest, and clean-consumer tested before CI
publishes the final GitHub release. Each registry is gated only by its
`*_PUBLISH_ENABLED` repository variable, so a tag publishes wherever those are
`true` when it runs — check them first. See
[`docs/releasing.md`](docs/releasing.md) for the activation checklist,
publisher bootstrap, approval boundary, and partial-publication recovery
procedure.

Release and packaging changes also run the same job graph in non-publishing
rehearsal mode. The rehearsal builds and clean-installs every exact artifact,
exercises the npm tarball in Node and Firefox, and verifies the checksums,
manifest, SBOM, and intended GitHub release inventory without requesting
registry or deployment authority.

## L-USDT examples

Every language has `lusdt_submarine` and `lusdt_reverse` examples for the complete
L-USDT/BTC workflow. In [Rust](examples/README.md):

```bash
cargo run --example lusdt_submarine
cargo run --example lusdt_reverse
```

The submarine example covers validated L-USDT funding for a BTC Lightning
invoice. The reverse example covers response validation and the wallet-neutral,
caller-funded PSET claim flow required to receive L-USDT while paying Liquid
fees in L-BTC.

The L-USDT asset id is never taken from the maker. `LiquidAssetContext::trusted_lusdt`
resolves it from the canonical Liquid USDt on mainnet, or from a caller pin
(`lusdt_asset_id` on the binding requests, `LUSDT_ASSET_ID` in the examples) on
testnet and regtest, and only cross-checks the maker's pair card against it. A
create response is then validated against that trusted context.

## USDT-RGB wallet integration

The Rust core, UniFFI/Python and wasm/TypeScript expose RGB-on-Bitcoin submarine
and reverse swaps. The caller pins the RGB contract when creating the swap.
The SDK validates the HTLC and prepares/signs claim or refund PSBTs; the caller's
rgb-lib wallet transfers the asset, validates consignments, funds fees if needed,
colors the PSBT and completes its wallet operation after broadcast.

See [the RGB swap guide](docs/rgb-swaps.md),
[Python bindings](packages/python/README.md#usdt-rgb-swaps) and
[TypeScript bindings](packages/typescript/README.md#usdt-rgb-swaps). The
`rgb_htlc` example of [each language](examples/README.md) demonstrates the wallet
adapter boundary. Live rgb-lib regtest validation is recorded in [the native example](regtest/rgb/README.md).

## On-chain BTC <-> USDT-RGB swaps

The maker also swaps on-chain BTC and USDT-RGB (`BTC@L1/USDT-RGB@L1`,
`USDT-RGB@L1/BTC@L1`) in a single transaction, over `/v2/swap/atomic/*`. These are
not Boltz chain swaps: one transaction moves both legs, with no HTLC, no
timelock and no refund. Either it confirms and both sides are paid, or it never
reaches the chain.

The SDK quotes, verifies and tracks; the taker's rgb-lib wallet signs. The
offer, request, proposal and completion are rgb-lib messages passed through as
JSON:

1. `quote` — the quote is verified against the request and your
   `expectations` (asset id, network, fee ceilings, `minToAmount` /
   `maxFromAmount`), and the offer against the quote, before it is returned.
   Feed `quote.offer` to the wallet's `accept_swap_offer`.
2. `request` — posts the wallet's `OnchainSwapRequest` and returns the maker's
   unsigned proposal. It takes the wallet's coins (rgb-lib's `list_unspents`)
   and refuses a proposal that lists any of them as the maker's. Sign it with
   `complete_swap_proposal`.
3. `complete` — posts the signed `OnchainSwapCompletion`; the maker signs last
   and broadcasts. Finish in the wallet with `accept_swap_transfers`.
4. `status` / `track` — poll until a terminal state (`transaction.claimed`
   means settled).

```ts
import { RgbOnchainSwaps, RGB_ONCHAIN_BTC_TO_USDT_RGB, SwapClient, init } from "kaleidoswap";

await init();
const onchain = new RgbOnchainSwaps(new SwapClient(makerUrl));

const quote = await onchain.quote(
  { pair: RGB_ONCHAIN_BTC_TO_USDT_RGB, amount: 100_000n, direction: "from" },
  { assetId, bitcoinNetwork: "Regtest", maxNetworkFeeSat: 10_000n, minToAmount },
);
// wallet: accept_swap_offer(quote.offer) -> requestJson
const { proposal } = await onchain.request(quote.id, requestJson, walletOutpoints);
// wallet: complete_swap_proposal(proposal) -> completionJson
const { txid } = await onchain.complete(quote.id, completionJson);
const final = await onchain.track(quote.id);
```

Amounts are in base units (sats, or USDT-RGB's 6-decimal units), not the pair
card's display units. `maxServiceFee` only bounds the fee the maker declares,
so set `minToAmount` (or `maxFromAmount` for a `to` quote) to bound the price.

The same flow is `rgb_onchain_pairs` / `rgb_onchain_quote` /
`rgb_onchain_request` / `rgb_onchain_complete` / `rgb_onchain_swap` on
`BoltzApiClientV2` in Rust (types in `kaleidoswap::rgb::onchain`) and on
`SwapClient` in Python and React Native, where the methods are camel case.
Before 0.21.0 these were named `atomic`; the old names still work and are
deprecated. The full walkthrough is the `rgb_onchain` example of
[each language](examples/README.md).
Wallets need an rgb-lib with kaleidoswap/rgb-lib#18. The live signet maker
ships these pairs disabled; use a regtest maker.

---

# The swap engine (Boltz protocol)

The engine builds a `one-time use and dispose wallet` for the following bitcoin script:

NORMAL (SUBMARINE) SWAP:

```
    HASH160 <hash of the preimage> 
    EQUAL
    IF <receiver public key>
    ELSE <timeout block height> 
    CHECKLOCKTIMEVERIFY
    DROP <sender public key> 
    ENDIF
    CHECKSIG
```

REVERSE SWAP:

```
    SIZE
    [32]
    EQUAL
    IF
    HASH160 <hash of the preimage>
    EQUALVERIFY <receiver public key>
    ELSE
    DROP <timeout block height>
    CLTV
    DROP <sender public key> 
    ENDIF
    CHECKSIG
```

This script captures the following spending conditions:

```
Either; a preimage and the receiver's signature is required // happy case (claimTx)
Or; after a timeout the senders signature is required. // dispute (refundTx)
```

The `receiver` will be able to claim the funds on-chain.
We are the receiver in case of a reverse swap; the swap service is in case of a normal swap.

The `sender` will be able to claim funds on LN, once the receiver claims the on-chain funds and reveals the preimage.
We are the sender in the case of a normal swap, and the swap service is in the case of a reverse swap.

## Procedure

There is no requirement for a database as we will not persist any data.

We simply create keys, build a script, generate a single address corresponding to this key, watch the address for
payment and spend the utxo by building a transaction, solving the spending conditions and broadcasting.
We do not need to store transaction history or address indexes etc. This has to be handled by the client.

The client must ensure that they are rotating the keys and preimages being used. There are helper structs and methods
for this (`SwapMasterKey`, `Preimage`).

In the case of `normal swaps`; in the happy case the swap service pays our invoice and claims the on-chain funds.
The client (us) will ONLY be required to create the swap script and spend it in case the service cheats and we need to
claim back funds onchain from the script after a timeout.
We would be the `sender`; and can only spend after a timeout in case of a dispute.

In the case of `reverse swaps`; in the happy case, the client (us) will ALWAYS be required to build and spend from the
script to claim on-chain funds.
We would be the `receiver`, and the solution we have to create for the reverse swap is the `preimage` of a hash and a
signature from our key.

The standard procedure for a `reverse swap` happy case:

- Create a `keypair.{seckey,pubkey}`
- Create a random secret (preimage)
- Create `hash`=sha256(preimage)
- Share `keypair.pubkey` and `hash` with the swap service
- The service uses this to create the script on its end and sends it back as a `swap tree` along with
  an LN `invoice` for us to pay and an onchain `address` that it will fund for us to claim
- The service also returns its `pubkey` and the `timeout` used
- Verify the response and the preimage used in the invoice (the service cannot claim the invoice until the
  preimage is known)
- Build the script on our end using: `our_pubkey, hash, service_pubkey and timeout`
- Generate the address from the script and check for a match against the `address` provided
- Pay the `invoice`
- The service confirms the `invoice` paid and funds the `address`, creating a utxo that we can spend
- Construct a transaction to spend this utxo, solving hashlock + signature
- Sweep the utxo to your existing bitcoin wallet
- Once the utxo is spent, the preimage is publicly revealed and the service can claim the `invoice`

### Liquid

The procedure for liquid is the same as Bitcoin, with the addition of blinding logic associated with `Asset` and `Value`.

## Core Libraries/API

- [boltz](https://docs.boltz.exchange/v/api/api)
- [bitcoin](https://docs.rs/bitcoin)
- [elements](https://docs.rs/elements)
- [lightning-invoice](https://docs.rs/lightning-invoice/latest/lightning_invoice/)
- Chain data access
    - [electrum-client](https://docs.rs/electrum-client/latest/electrum_client/)
    - [esplora](https://github.com/blockstream/esplora/blob/master/API.md)

## WASM

This crate supports WASM.

When building for WASM, only `esplora` can be used for chain data access (`electrum` isn't compatible).

### Prerequisites

#### Building WASM

* Install [wasm-pack](https://rustwasm.github.io/docs/wasm-pack/): `cargo install wasm-pack`
* (Mac Only) Install [llvm](https://llvm.org/): `brew install llvm@21` (the
  Makefile prefers the versioned `llvm@21` keg and falls back to unversioned
  `llvm`) — needed to cross-compile secp256k1's C to wasm

#### Testing WASM

* Install the default testing browser [Firefox](https://www.mozilla.org/en-US/firefox/)
* When testing on Safari:
    * Enable safaridriver (might need sudo): `safaridriver --enable`
* When testing on Chrome:
    * Install chromedriver: `brew install chromedriver`

    + (Mac Only) Allow use of chromeriver if the first run fails:
      ` Settings > Privacy & Security > Allow use of chromedriver`

## Tests

The best place to start diving into this repo is the `tests` directory. This contains integration tests for bitcoin and
liquid, with complete examples of library usage.

Run all tests, except the ones that require a local docker regtest environment:

```bash
make cargo-test
```

### Regtest tests

To run the complete regtest integration tests you first need to start the regtest environment (requires initializing
git submodules):

```bash
./regtest/start.sh
make cargo-regtest-test
./regtest/stop.sh
```

### Testing WASM

Tests can be run in the browser using WASM. By default Firefox is used, but there are alternative make targets for
Chrome and Safari.

```bash
make wasm-test # runs tests that don't require the regtest environment

make wasm-regtest-test # runs regtest tests (requires the regtest environment)
```

## Assumptions

This library makes the following assumptions:

- A reverse swap has one designated HTLC input. Discovery may return multiple UTXOs, but the SDK selects only the
  output matching the exact script, asset, amount, and expected transaction id when one is available.

- Bitcoin reverse swap sweep/drain is 1 output

- The legacy single-input Liquid claim/refund path is L-BTC-only: one payout output and one explicit policy-asset fee
  output. The payout is confidential when the destination address carries a blinding key and explicit otherwise, except
  that a confidential HTLC cannot be swept to an explicit destination — its input blinding factors would have no
  blinded output to balance against. Magic routing is also L-BTC-only.

- Liquid HTLC discovery validates the exact script, asset, and transaction. Claims and all L-USDT spends also require
  the exact expected amount; legacy L-BTC refunds intentionally reclaim the positive amount actually locked so an
  underpayment remains refundable. L-BTC HTLCs may be confidential with their matching blinding key or explicit
  without one; native L-USDT HTLCs are explicit and must not include a key. L-USDT spending uses the caller-funded
  PSET flow because its Elements fee must be paid separately in L-BTC.

- Caller-funded PSET finalization is offline. The wallet must source real, spendable Liquid inputs; the SDK validates
  their commitments and any supplied full previous transactions, but cannot prove chain inclusion without a backend.

# Acknowledgment

This repository is a fork of [boltz-rust](https://github.com/SatoshiPortal/boltz-rust),
developed and maintained by Bull Bitcoin (www.bullbitcoin.com) — the swap engine
at the core of this SDK is their work (MIT licensed).

[`CHANGELOG.md`](CHANGELOG.md) covers KaleidoSwap SDK, including the upstream
changes each release brings in. For upstream's own history, see
[`CHANGELOG.upstream.md`](CHANGELOG.upstream.md) up to the fork and the
[current `boltz-rust` changelog](https://github.com/SatoshiPortal/boltz-rust/blob/trunk/CHANGELOG.md).

Upstream declares MIT in its `Cargo.toml` but ships no `LICENSE` file and no
copyright notice, so there is no upstream notice to reproduce verbatim. Our
[`LICENSE`](LICENSE) therefore records the attribution on their behalf, as a
stacked copyright line covering the boltz-rust contributors alongside
KaleidoSwap. The year span is derived from the upstream commits carried in this
repository's history; the authoritative contributor list is the upstream
repository itself.

Special thanks (from the upstream project) to:

- [michael1011](https://github.com/michael1011) for guidance on implementation and swaps
- [stratospher](https://github.com/stratospher) for contributions and pairing through liquid
  confidential transactions
- [RCasatta](https://github.com/RCasatta) for guidance on liquid

---

Product overview on the dedicated [website page](https://kaleidoswap.com/products/sdk).
