# Rust examples

Two folders, the same examples in every language
([Rust](README.md), [Python](../packages/python/examples/README.md), [TypeScript](../packages/typescript/examples/README.md),
[React Native](../packages/react-native/examples/README.md)):

- **`simple/`** uses the high-level `kaleidoswap::KaleidoSwap` surface: you name what you pay
  and what you receive, and the SDK prices the route, checks the maker's
  response, persists the swap, and claims or refunds on its own. Start here.
- **`advanced/`** drives the swap engine step by step: pair cards, create
  requests, scripts, claim and refund transactions. Use it when you own those
  steps yourself, or for a route `simple/` does not serve yet.

Cargo only discovers top-level examples, so each one is named in `Cargo.toml` and
run by that name:

```bash
cargo run --example pairs
```

## `simple/`

| `cargo run --example` | What it does                                                                      | Needs                                                       |
| --------------------- | --------------------------------------------------------------------------------- | ----------------------------------------------------------- |
| `simple_submarine`    | On-chain BTC → a Lightning invoice; refunds on its own if it fails.               | `KALEIDO_SWAP_MNEMONIC`, `BOLT11_INVOICE`, `REFUND_ADDRESS` |
| `simple_reverse`      | A Lightning payment → L-BTC on Liquid; claims on its own.                         | `KALEIDO_SWAP_MNEMONIC`, `LIQUID_CLAIM_ADDRESS`             |
| `simple_resume`       | Finishes or refunds what a previous run left in the store, then follows the rest. | `KALEIDO_SWAP_MNEMONIC`                                     |

Their store, which holds every swap until it ends, is `examples/swaps/simple/`.
It hands out each swap index exactly once, so there is no index to manage. They
run against signet.

## `advanced/`

| `cargo run --example` | What it does                                                                              | Needs                                                                                |
| --------------------- | ----------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| `pairs`               | Prints every route the maker will trade, and on what terms.                               | nothing                                                                              |
| `advanced_submarine`  | On-chain BTC → a Lightning invoice. Prints what to fund; refunds if the maker cannot pay. | `KALEIDO_SWAP_MNEMONIC`, `BOLT11_INVOICE`, `REFUND_ADDRESS`                          |
| `advanced_reverse`    | A Lightning payment → on-chain BTC. Claims once the lockup confirms.                      | `KALEIDO_SWAP_MNEMONIC`, `BTC_CLAIM_ADDRESS`                                         |
| `chain`               | On-chain BTC → L-BTC on Liquid. Prints what to fund; claims, or refunds.                  | `KALEIDO_SWAP_MNEMONIC`, `LIQUID_CLAIM_ADDRESS`, `REFUND_ADDRESS`                    |
| `lusdt_submarine`     | L-USDT on Liquid → a Lightning invoice.                                                   | `KALEIDO_SWAP_MNEMONIC`, `BOLT11_INVOICE`, `LUSDT_ASSET_ID`                          |
| `lusdt_reverse`       | A Lightning payment → L-USDT on Liquid. Your Liquid wallet pays the claim's fee.          | `KALEIDO_SWAP_MNEMONIC`, `LUSDT_ASSET_ID`, `LUSDT_CLAIM_ADDRESS`                     |
| `corridor`            | Quotes the Arkade Intents corridor both ways. Funds nothing.                              | nothing                                                                              |
| `rgb_htlc`            | Claim and refund helpers for a USDT-RGB swap over Lightning. Not a live swap.             | an rgb-lib wallet                                                                    |
| `rgb_onchain`         | Quotes, checks and tracks an on-chain BTC ↔ USDT-RGB swap; rgb-lib signs.                 | `USDT_RGB_ASSET_ID`, `RGB_ONCHAIN_MIN_TO_AMOUNT`, an rgb-lib wallet, a regtest maker |

Start with `pairs`: if it prints a table, the SDK and the maker are reachable and
everything else is configuration.

Each swap writes its create response to `examples/swaps/advanced/<id>.json`
before any money moves. Like the store, it carries the maker's `swap_auth`,
issued once, that a cooperative refund or claim needs. Both folders are
gitignored; treat them as secret.

`corridor` is safe to run as-is: its default inputs are undecodable on purpose,
so the maker refuses before reserving anything.

## The swap mnemonic

Swap keys and preimages derive from a **swap mnemonic**, a BIP85 child of your
wallet mnemonic, never the wallet mnemonic itself. Create it once and persist
it:

```rust
use kaleidoswap::network::Network;
use kaleidoswap::util::secrets::SwapMasterKey;

let master = SwapMasterKey::new(wallet_mnemonic, wallet_passphrase, Network::Signet)?;
println!("persist this swap mnemonic securely: {}", master.mnemonic);
# Ok::<(), kaleidoswap::error::Error>(())
```

In `advanced/`, `KALEIDO_SWAP_INDEX` picks the child key of one swap. **Reusing an
index reuses claim and refund material**, so an application keeps a persisted
counter, not an environment variable.

## Configuration

| Variable                                                        | Default                             | Meaning                                                                            |
| --------------------------------------------------------------- | ----------------------------------- | ---------------------------------------------------------------------------------- |
| `KALEIDO_NETWORK`                                               | `signet`                            | `advanced/`: `signet` (the live maker) or `regtest` (this repository's harness)    |
| `KALEIDO_MAKER_URL`                                             | the network's maker                 | `advanced/`: the maker's `/v2` base URL                                            |
| `KALEIDO_SWAP_MNEMONIC`                                         | —                                   | The persisted 12-word swap mnemonic                                                |
| `KALEIDO_SWAP_INDEX`                                            | `0`                                 | `advanced/`: this swap's child index. Never reuse one; `chain` also takes the next |
| `KALEIDO_WAIT_TIMEOUT_SECS`                                     | `3600`                              | `advanced/`: how long to wait for a status or a wallet's file                      |
| `BITCOIN_ESPLORA_URL`                                           | the network's                       | `advanced/`: Bitcoin chain access. Signet is Mutinynet                             |
| `LIQUID_ESPLORA_URL`                                            | the network's                       | `advanced/`: Liquid chain access. Signet is Liquid testnet                         |
| `BOLT11_INVOICE`                                                | —                                   | The Lightning invoice the maker should pay                                         |
| `REFUND_ADDRESS`                                                | —                                   | Where refunded bitcoin lands                                                       |
| `BTC_CLAIM_ADDRESS`                                             | —                                   | Where claimed bitcoin lands                                                        |
| `LIQUID_CLAIM_ADDRESS`                                          | —                                   | Where claimed L-BTC lands                                                          |
| `INVOICE_AMOUNT_SATS`                                           | `50000`                             | `advanced/`: size of a reverse swap                                                |
| `LOCKUP_AMOUNT_SATS`                                            | `50000`                             | Size of a chain swap                                                               |
| `LUSDT_ASSET_ID`                                                | —                                   | The L-USDT asset the swap must carry                                               |
| `LUSDT_CLAIM_ADDRESS`                                           | —                                   | Where claimed L-USDT lands                                                         |
| `MAX_CLAIM_FEE_SATS`                                            | the pair card's                     | `lusdt_reverse`: the most L-BTC the claim may pay in fees                          |
| `LUSDT_PSET_TEMPLATE`                                           | `lusdt-reverse-claim-template.json` | The file the SDK writes for your Liquid wallet                                     |
| `LUSDT_FUNDED_PSET`                                             | `lusdt-reverse-funded-pset.json`    | The file your Liquid wallet answers with                                           |
| `ARK_RECEIVE_SATS`                                              | `12000`                             | Amount of the corridor's receive quote                                             |
| `ARK_PAYOUT_ADDRESS`, `ARK_PAYOUT_PUBKEY`, `ARK_REFUND_ADDRESS` | undecodable                         | Your Ark wallet's, for a real corridor quote                                       |
| `USDT_RGB_ASSET_ID`                                             | —                                   | The `rgb:…` contract your wallet holds                                             |
| `RGB_ONCHAIN_PAIR`                                              | `BTC@L1/USDT-RGB@L1`                | Direction of the on-chain RGB swap                                                 |
| `RGB_ONCHAIN_AMOUNT`                                            | `100000`                            | What you send, in base units                                                       |
| `RGB_ONCHAIN_MIN_TO_AMOUNT`                                     | —                                   | The least you accept to receive, in base units                                     |
| `RGB_ONCHAIN_MAX_FEE_SAT`                                       | `10000`                             | The most the transaction may pay in miner fees                                     |
| `RGB_ONCHAIN_SWAP_ID`                                           | —                                   | The quote's id, for the `request` and `complete` steps                             |
| `RGB_ONCHAIN_DIR`                                               | `rgb-onchain-swap`                  | Where the wallet's messages are exchanged                                          |
| `RGB_BITCOIN_NETWORK`                                           | the network's                       | rgb-lib's network name for the wallet                                              |

Signet settles on **Mutinynet**. Never pair it with a testnet3 endpoint: the two
encode addresses identically, so a mismatch raises no error.

## The L-USDT claim's two files

An L-USDT lockup holds no L-BTC, so `lusdt_reverse` cannot pay the claim's fee from
it. Once the lockup confirms it writes a `LiquidPsetTemplate` to
`LUSDT_PSET_TEMPLATE` and waits for `LUSDT_FUNDED_PSET`.

An application-specific Liquid wallet adapter must:

1. Decode the template PSET.
2. Preserve the protected swap input and L-USDT payment output.
3. Add a real L-BTC input to pay the Elements fee.
4. Add optional L-BTC change and one explicit fee output, without exceeding
   `maxFee`.
5. Blind outputs when the destination requires it and sign only wallet-owned
   inputs.
6. Write this `FundedLiquidPset` JSON to `LUSDT_FUNDED_PSET`:

```json
{
  "pset": "cHNldP8...",
  "paymentOutputSecrets": {
    "assetId": "<L-USDT asset id>",
    "value": 10000000,
    "assetBlindingFactor": "<32-byte hex>",
    "valueBlindingFactor": "<32-byte hex>"
  }
}
```

The example verifies the funded PSET, adds only the protected swap
witness, broadcasts the claim, and waits for `invoice.settled`. It will reject
asset substitution, payout skimming, excess fees, duplicate inputs, changed
prevouts, or confidentiality downgrades.

`LUSDT_ASSET_ID` pins the asset. L-USDT is issued per deployment on testnet and
regtest, so there is no default; the maker's pair card is only cross-checked
against it.

## USDT-RGB and rgb-lib

`rgb_htlc` is the boundary between the SDK and an rgb-lib wallet, for a swap that
goes over Lightning: see [the RGB swap guide](../docs/rgb-swaps.md).

`rgb_onchain` leaves the signing to the wallet's rgb-lib. Use one with
kaleidoswap/rgb-lib#18: earlier versions sign every input the wallet owns, so a
maker could list one of your coins among its own inputs. The example therefore
reads the wallet's `list_unspents` output from `unspents.json`, and the SDK
refuses a proposal that lists any of them as the maker's. Amounts are in base
units, not the pair card's display units.

## Probes

`probes/` holds programs that check the maker or the SDK by hand. They are not
examples, and only Rust has them:

| `cargo run --example`       | What it does                                                                                   |
| --------------------------- | ---------------------------------------------------------------------------------------------- |
| `signet_smoke`              | Live checks against the signet maker: defaults, pairs, chain tip, a validated unfunded create. |
| `kaleido_attribution_probe` | Checks that a swap created through `KaleidoMakerClient` arrives attributed at the maker.       |
| `multiout_battletest`       | Reverse-swap claims that pay two outputs. Creates real swaps.                                  |

## What these examples do not do

- **They own no wallet.** They print an address and an amount; funding it is
  your wallet's job, and so are the L-USDT claim's fee and the RGB signatures.
- **They are not a key-storage recommendation.** Keep the swap mnemonic in secure
  storage, and persist the swap id, index, pair card, create response and current
  state before funding or paying.
