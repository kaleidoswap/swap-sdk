# RGB HTLC wire contract, version 1

These fixtures are independent of the SDK's implementation and its synthetic
binding vectors. `wire-contract.json` was captured from a real maker's
`GET /v2/swap/{submarine,reverse}` and both POST create routes on a test stack,
with rgb-lib's recipient encoder. No response fields were replaced after capture.

Pinned sources:

- rgb-lib revision `96f039d975cf2a83712c3c0a90e703621d445425`.
- rgb-invoicing `0.11.1-rc.11`, as resolved by the maker's lockfile.

The valid contract id is a test pin; the asset was **not issued**. The invoices,
swap-auth tokens, preimage and blinding values belong only to the disposable test
state. There are no wallet secrets, consignments, RGB proofs or live funds here.
The invoice timestamps, swap ids and blinding values vary on recapture. Freeze
one capture in both repositories; tests never regenerate it automatically.

`rgb-golden-vectors.json` includes recipient round trips on all six RGB
networks, for both actual maker HTLC scripts; a reference unsigned claim PSBT
built by the maker; and the fee model.
The claim prevout is synthetic (`11…11:0`) and its destination is the generator
point's P2TR script. The PSBT has no RGB commitment or proof. The SDK compares
its unsigned transaction and prevout with this independently produced PSBT.

The identity quote card uses 8-decimal accounting while the test contract uses
6 decimals. The 100,000-sat invoice needs 1,005 RGB units in the submarine
(470-sat miner cost, rounded up) and pays 969 RGB units in reverse (1,521-sat
HTLC plus 1,560-sat lock fee, rounded down). Pair limits use input asset units;
miner fees use output asset units. The reverse card rounds its 3,081-sat cost
up to 31 RGB units; the submarine card reports 470 BTC sats.

## Run the SDK check

```sh
BITCOIND_SKIP_DOWNLOAD=1 ELEMENTSD_SKIP_DOWNLOAD=1 cargo test --test rgb_contract
```

## Recapture

The maker keeps the same JSON files and tests against them. A recapture has to
update both copies. The separate
[native regtest example](../../../examples/rgb-regtest/README.md) validates real
wallets, issued assets, RGB coloring/consignments and spends; its
[sanitized run report](../../../examples/rgb-regtest/validation-report.json)
records a successful Phase 4 run.
