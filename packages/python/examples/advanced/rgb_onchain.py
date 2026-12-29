"""On-chain BTC <-> USDT-RGB swap in one transaction: no HTLC and no refund.
The SDK quotes, verifies and tracks; the two signing steps belong to an rgb-lib
wallet, so this example hands them over in files:

    python examples/advanced/rgb_onchain.py
      Quote and verify. Writes the offer to $RGB_ONCHAIN_DIR/offer.json and
      stops. Feed it to the wallet's accept_swap_offer; save the request.

    RGB_ONCHAIN_SWAP_ID=... python examples/advanced/rgb_onchain.py request
      Posts request.json, writes proposal.json. Needs the wallet's
      list_unspents output in unspents.json: a proposal that lists any of those
      coins as the maker's is refused. Feed proposal.json to
      complete_swap_proposal; save the completion.

    RGB_ONCHAIN_SWAP_ID=... python examples/advanced/rgb_onchain.py complete
      Posts completion.json; the maker signs last and broadcasts. Writes
      finalized.json for accept_swap_transfers, then tracks the swap to a
      terminal state.

The live signet maker ships these pairs disabled; run it against a regtest
maker with `KALEIDO_NETWORK=regtest`.
"""

import asyncio
import json
import os
import pathlib
import sys
import time

import kaleidoswap as sdk

from common import api_client, network, optional_int, required_env

TERMINAL = {
    sdk.RgbOnchainSwapState.CLAIMED,
    sdk.RgbOnchainSwapState.EXPIRED,
    sdk.RgbOnchainSwapState.CANCELLED,
    sdk.RgbOnchainSwapState.FAILED,
}


async def quote(api, net, folder):
    pair = os.environ.get("RGB_ONCHAIN_PAIR", "BTC@L1/USDT-RGB@L1")
    source, _, to = pair.partition("/")
    card = (await api.rgb_onchain_pairs()).get(source, {}).get(to)
    if card is None:
        raise SystemExit(f"the maker does not serve {pair}")
    print(
        f"{pair}: rate {card.rate}, {card.fees.percentage}% fee, "
        f"limits {card.limits.minimal}..{card.limits.maximal}"
    )

    # Raises unless the quote, and the offer in it, are what we asked.
    answer = await api.rgb_onchain_quote(
        sdk.RgbOnchainQuoteRequest(
            pair=pair,
            amount=optional_int("RGB_ONCHAIN_AMOUNT", 100_000),
            direction=sdk.RgbOnchainAmountDirection.FROM,
        ),
        sdk.RgbOnchainQuoteExpectations(
            asset_id=required_env("USDT_RGB_ASSET_ID"),
            # rgb-lib's network name for the wallet; check yours for signet.
            bitcoin_network=os.environ.get(
                "RGB_BITCOIN_NETWORK", net.name.capitalize()
            ),
            proxy_url=None,
            max_network_fee_sat=optional_int("RGB_ONCHAIN_MAX_FEE_SAT", 10_000),
            max_service_fee=None,
            # The price protection: the least you accept to receive, in the
            # output asset's base units (sats, or USDT-RGB's 6-decimal units).
            # max_service_fee alone would not bound it.
            min_to_amount=int(required_env("RGB_ONCHAIN_MIN_TO_AMOUNT")),
            max_from_amount=None,
            max_offer_ttl_secs=3_600,
            # Sats each RGB output carries; rgb-lib's default is 1,000.
            max_rgb_output_sat=2_000,
        ),
        int(time.time()),
    )
    (folder / "offer.json").write_text(answer.offer_json)
    print(f"quote {answer.id}")
    print(f"  you send:    {answer.from_amount}")
    print(f"  you receive: {answer.to_amount} (fee {answer.service_fee})")
    print(f"  miner fee:   {answer.network_fee_sat} sat, on top")
    print(f"  request by:  {answer.expires_at} (unix seconds)")
    print(
        f"\noffer written to {folder / 'offer.json'}. Run accept_swap_offer, save "
        f"request.json beside it, then:\n  RGB_ONCHAIN_SWAP_ID={answer.id} "
        "python examples/advanced/rgb_onchain.py request"
    )


async def request(api, folder):
    swap_id = required_env("RGB_ONCHAIN_SWAP_ID")
    # Every coin the wallet holds: rgb-lib's list_unspents. rgb-lib before
    # kaleidoswap/rgb-lib#18 signs any of them a proposal lists, so the SDK
    # refuses a proposal that lists one as the maker's.
    unspents = json.loads((folder / "unspents.json").read_text())
    answer = await api.rgb_onchain_request(
        swap_id,
        (folder / "request.json").read_text(),
        [
            sdk.RgbOnchainOutpoint(
                txid=unspent["utxo"]["outpoint"]["txid"],
                vout=unspent["utxo"]["outpoint"]["vout"],
            )
            for unspent in unspents
        ],
    )
    (folder / "proposal.json").write_text(answer.proposal_json)
    print("maker inputs (none of them yours):")
    for outpoint in answer.maker_inputs:
        print(f"  {outpoint.txid}:{outpoint.vout}")
    print(
        f"{swap_id}: {answer.status}. Run complete_swap_proposal on proposal.json, "
        "save completion.json, then: python examples/advanced/rgb_onchain.py complete"
    )


async def complete(api, folder):
    swap_id = required_env("RGB_ONCHAIN_SWAP_ID")
    done = await api.rgb_onchain_complete(
        swap_id, (folder / "completion.json").read_text()
    )
    (folder / "finalized.json").write_text(done.completion_json)
    print(f"{swap_id}: broadcast {done.txid}")
    while True:
        swap = await api.rgb_onchain_swap(swap_id)
        print(f"  {swap.state} ({swap.confirmations} confirmations)")
        if swap.status in TERMINAL:
            break
        await asyncio.sleep(5)
    if swap.status != sdk.RgbOnchainSwapState.CLAIMED:
        raise SystemExit(f"swap {swap_id} ended {swap.state}, not settled")
    print("Done. Run accept_swap_transfers with finalized.json.")


async def main():
    net = network()
    api = api_client(net)
    folder = pathlib.Path(os.environ.get("RGB_ONCHAIN_DIR", "rgb-onchain-swap"))
    folder.mkdir(parents=True, exist_ok=True)
    step = sys.argv[1] if len(sys.argv) > 1 else "quote"
    if step == "quote":
        await quote(api, net, folder)
    elif step == "request":
        await request(api, folder)
    elif step == "complete":
        await complete(api, folder)
    else:
        raise SystemExit(f"unknown step {step}: quote | request | complete")


if __name__ == "__main__":
    asyncio.run(main())
