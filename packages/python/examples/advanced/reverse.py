"""Reverse swap with the engine: a Lightning payment -> on-chain BTC.

The maker locks bitcoin once its hold invoice is paid, and we claim it with the
preimage. Every step is the caller's: pin the pair card, create, check the
timeout against our own chain tip, persist, then claim on confirmation. The
only manual step is paying the printed invoice.
../simple/reverse.py is a reverse swap through `KaleidoSwap`.

    KALEIDO_SWAP_MNEMONIC="…12 words…" BTC_CLAIM_ADDRESS="tb1…" \\
    python examples/advanced/reverse.py
"""

import asyncio

import kaleidoswap as sdk

from common import (
    api_client,
    bitcoin_address,
    chain_client,
    check_limits,
    network,
    optional_int,
    save_swap,
    swap_keys,
    wait_for_status,
)

# Blocks the lockup must have left before its timeout when we pay: room to
# confirm, then the claim path's own safety margin.
MIN_TIMEOUT_HEADROOM_BLOCKS = 12


async def main():
    net = network()
    bitcoin = sdk.btc_chain_from_network(net)
    api = api_client(net)
    chain = chain_client(net)
    amount = optional_int("INVOICE_AMOUNT_SATS", 50_000)
    claim_address = bitcoin_address("BTC_CLAIM_ADDRESS", net)
    swap_index, master = swap_keys(net)
    claim_key = master.derive_swap_key(swap_index)
    preimage = master.derive_preimage(swap_index)

    # Passing the card's hash back is what holds the maker to these terms.
    card = (await api.get_reverse_pairs()).pairs.get("BTC", {}).get("BTC")
    if card is None:
        raise SystemExit("the maker does not advertise the BTC -> BTC reverse pair")
    check_limits(amount, card.limits)

    # Returns only a response whose invoice carries our amount and payment
    # hash, and whose lockup our key can claim. Never pay without that.
    response = await api.create_reverse_swap(
        sdk.CreateReverseRequest(
            _from=bitcoin,
            to=bitcoin,
            invoice_amount=amount,
            preimage_hash=preimage.sha256(),
            claim_public_key=claim_key.public(),
            pair_hash=card.hash,
        )
    )
    # The maker refunds its lockup at the timeout. Check it against our own
    # chain tip, never the maker's: a nearly mature lockup is not one to pay.
    sdk.validate_reverse_timeout_headroom(
        response, await chain.bitcoin_tip_height(), MIN_TIMEOUT_HEADROOM_BLOCKS
    )
    script = sdk.SwapScript.from_reverse(bitcoin, response, claim_key.public())
    saved = save_swap(net, swap_index, response)

    print(f"swap id:    {response.id}")
    print(f"swap index: {swap_index}  (never reuse it)")
    print(f"saved to:   {saved}")
    print(f"\nPay this invoice ({amount} sat):\n\n{response.invoice}\n")
    print("Waiting for the maker's lockup to confirm.")
    await wait_for_status(api, response.id, "transaction.confirmed")

    # The claim reveals the preimage, so `construct_claim` checks the lockup on
    # our chain client first: confirmed, and clear of the timeout. The maker
    # co-signs a key-path claim; the script path needs nothing from it.
    def params(cooperative):
        return sdk.SwapTransactionParams(
            output_address=claim_address,
            fee=sdk.Fee.RELATIVE(2.0),
            swap_id=response.id,
            keys=claim_key,
            chain_client=chain,
            boltz_api=api,
            options=sdk.TransactionOptions(
                cooperative=cooperative, swap_auth=response.swap_auth
            ),
        )

    try:
        claim = await script.construct_claim(preimage, params(True))
    except sdk.Error as error:
        print(f"cooperative claim unavailable ({error}); claiming by script path")
        claim = await script.construct_claim(preimage, params(False))
    print(f"\nclaim broadcast: {await chain.broadcast_tx(claim)}")

    # The maker settles the hold invoice once it sees the preimage on chain.
    await wait_for_status(api, response.id, "invoice.settled")
    print(f"\nDone: {response.onchain_amount} sat claimed to {claim_address}")


if __name__ == "__main__":
    asyncio.run(main())
