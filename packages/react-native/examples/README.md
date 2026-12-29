# `kaleidoswap-react-native` examples

Two folders, the same examples in every language
([Rust](../../../examples/README.md), [Python](../../../bindings/python/examples/README.md),
[TypeScript](../../../typescript-sdk/examples/README.md)). Here they are functions, not
scripts: what the others read from the environment, these take as arguments.

- **`simple/`** uses the high-level `KaleidoSwap` surface: you name what you pay
  and what you receive, and the SDK prices the route, checks the maker's
  response, persists the swap, and claims or refunds on its own. Start here.
- **`advanced/`** drives the swap engine step by step: pair cards, create
  requests, scripts, claim and refund transactions. Use it when you own those
  steps yourself, or for a route `simple/` does not serve yet.

## `simple/`

| Example               | What it does                                                             | Needs                                                |
| --------------------- | ------------------------------------------------------------------------ | ---------------------------------------------------- |
| `simple/kaleido.ts`   | Builds the one `KaleidoSwap` the app shares. Call it once, at app scope. | a store directory, a swap mnemonic                   |
| `simple/resume.ts`    | Moves every stored swap one step, then follows the ones still in flight. | the `KaleidoSwap`                                    |
| `simple/submarine.ts` | On-chain BTC → a Lightning invoice; refunds on its own if it unwinds.    | the `KaleidoSwap`, an invoice, a refund address      |
| `simple/reverse.ts`   | A Lightning payment → L-BTC on Liquid.                                   | the `KaleidoSwap`, a Liquid address, 50k signet sats |

Build the instance once, call `resume` from a startup hook, and call the swaps
from a screen.

```ts
import { openKaleidoSwap } from "./examples/simple/kaleido";
import { resume } from "./examples/simple/resume";
import { reverse } from "./examples/simple/reverse";

// Once, at app scope. storeDir: see "The store directory" below.
const kaleido = openKaleidoSwap(storeDir, swapMnemonic);

// At every launch.
await resume(kaleido, (swapId, phase) => setPhase(swapId, SwapPhase[phase]));

// From a screen.
await reverse(
  kaleido,
  liquidAddress,
  (invoice) => setInvoice(invoice),
  (phase) => setPhase(undefined, SwapPhase[phase]),
);
```

- **The store directory** belongs in app-private storage that is not backed
  up: on iOS, a directory under `Library/Application Support` marked excluded
  from backup; on Android, the no-backup files directory
  (`Context.getNoBackupFilesDir()`); elsewhere, exclude it from backup. Every
  record carries the maker's `swapAuth` and the material a refund needs.
  `FileStore` creates the directory and keeps files owner-readable only.
- **Store rules.** A store belongs to exactly one swap mnemonic. Use one
  `FileStore` and one `KaleidoSwap` per store directory per process. Never
  reset, copy or restore a store from an older backup while its swap mnemonic
  is in use. If a store is lost, start a new swap mnemonic. Keep the store
  directory out of device and cloud backups, so that a restore never brings
  back an older copy of it.
- **The swap mnemonic** belongs in the Keychain or Keystore, not in app state.
- **Call `resume` at launch.** A swap has a deadline and a phone does not stay
  awake. `resume()` moves each stored swap one step; `resume.ts` then follows
  every swap in `report.resumed` to the end. A swap that ends `refunded` or
  `failed`, or one `resume()` could not move this pass, is reported; one it
  could not move stays in the store for the next launch and never stops the
  others.
- The module is native code, so none of this runs in Expo Go.
- **Not yet run on a device.** These examples use the Rust `FileStore` and
  `MnemonicSigner`, but the `{ onPhase }` listener passed to `watch` is a
  UniFFI foreign-trait callback from native code into Hermes, as is any
  `SwapStore` or `SwapSigner` you write in JavaScript. That path has not been
  run on an iOS or Android device yet; try your flow on signet on real
  hardware before you ship it.

## `advanced/`

| Example                       | What it does                                                                                 |
| ----------------------------- | -------------------------------------------------------------------------------------------- |
| `advanced/pairs.ts`           | Lists every route the maker will trade, and on what terms.                                   |
| `advanced/submarine.ts`       | On-chain BTC → a Lightning invoice. Hands you what to fund; refunds if the maker cannot pay. |
| `advanced/reverse.ts`         | A Lightning payment → on-chain BTC. Claims once the lockup confirms.                         |
| `advanced/chain.ts`           | On-chain BTC → L-BTC on Liquid. Hands you what to fund; claims, or refunds.                  |
| `advanced/lusdt_submarine.ts` | L-USDT on Liquid → a Lightning invoice.                                                      |
| `advanced/lusdt_reverse.ts`   | A Lightning payment → L-USDT on Liquid. Your Liquid wallet pays the claim's fee.             |
| `advanced/corridor.ts`        | Quotes the Arkade Intents corridor both ways. Funds nothing.                                 |
| `advanced/rgb_htlc.ts`        | Claim and refund helpers for a USDT-RGB swap over Lightning. Not a live swap.                |
| `advanced/rgb_onchain.ts`     | Quotes, checks and tracks an on-chain BTC ↔ USDT-RGB swap; rgb-lib signs.                    |

```ts
import { openEngine } from "./examples/advanced/common";
import { pairs } from "./examples/advanced/pairs";
import { reverse } from "./examples/advanced/reverse";

const engine = openEngine(swapMnemonic);
const routes = await pairs(engine.api);

const claimTxid = await reverse(
  engine,
  nextSwapIndex, // a persisted counter: never reuse an index
  50_000n,
  bitcoinAddress,
  saveSwap, // runs before any money moves
  (invoice) => setInvoice(invoice),
  (status) => setStatus(status),
);
```

- **There is no store here.** `saveSwap` must persist the create response, its
  `swapAuth` and the swap index before any money moves, with the same care as the
  store directory above.
- **Reusing a swap index reuses claim and refund material.** `chain` takes two:
  the one you pass and the next.
- **They poll while the app is awake.** `simple/` is the one that resumes a swap
  after the app was closed.

All of them are checked against the generated module, not run. After
`npm run ubrn:build` (or with the module generated by CI):

```sh
cd packages/react-native
npm run typecheck:examples
```
