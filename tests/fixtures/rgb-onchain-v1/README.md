# On-chain BTC <-> USDT-RGB wire capture, version 1

`wire-capture.json` holds every HTTP body of two real swaps, one per
pair, exactly as they crossed the wire: the taker's quote request, rgb-lib
request and signed completion, and the maker's quote, proposal, broadcast and
final status. Each body is stored as a JSON string so its numbers keep every
digit; the seal blindings are above 2^53. `now` is the taker's clock when the
quote arrived.

The quotes use `"direction": "from"`, as the SDK does. Both swaps settled
(`transaction.claimed`) on rgb-lib's regtest esplora and RGB proxy.

Pinned sources, captured 2026-10-13:

- kaleidoswap/rgb-lib `3b951094285f5fa606a63c1eee6ad167f1ab689f`, the
  maker's pin.

The wallets, the issued asset and the chain were disposable. There are no
mnemonics or keys here, only what the maker and the taker show each other:
PSBTs, outpoints, consignment endpoints and blindings. Swap ids, amounts and
timestamps change on recapture; freeze one capture and never regenerate it in
tests.

## Run the SDK check

```sh
BITCOIND_SKIP_DOWNLOAD=1 ELEMENTSD_SKIP_DOWNLOAD=1 cargo test --test rgb_onchain_contract
```

The TypeScript package replays the same file in `test/rgb-onchain.test.mjs`.

## Recapture

Run one swap per pair against a regtest maker with rgb-lib's `esplora` and
`proxy` services. Record each request body, the raw response text and
`GET /v2/swap/atomic/{id}` after the swap settles. Copy the bodies into
`wire-capture.json` and run both SDK checks again.
