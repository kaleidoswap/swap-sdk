"""Chain swap with the engine: on-chain BTC -> L-BTC on Liquid.

You lock bitcoin, the maker locks L-BTC against the same preimage, and we claim
it; if the maker never does, we refund the bitcoin. The two legs have
independent keys, so one swap takes two swap indexes: `KALEIDO_SWAP_INDEX`
claims and the next one refunds. The SDK owns no wallet, so it prints what to
fund.

    KALEIDO_SWAP_MNEMONIC="…12 words…" LIQUID_CLAIM_ADDRESS="tlq1…" \\
    REFUND_ADDRESS="tb1…" python examples/advanced/chain.py
"""

import asyncio

import kaleidoswap as sdk

from common import (
    api_client,
    bitcoin_address,
    chain_client,
    check_limits,
    liquid_address,
    network,
    optional_int,
    save_swap,
    swap_keys,
    wait_for_any,
    wait_for_status,
)

# Liquid blocks the maker's lock must have left before its timeout when we fund.
MIN_CLAIM_HEADROOM_BLOCKS = 120


async def main():
    net = network()
    bitcoin = sdk.btc_chain_from_network(net)
    liquid = sdk.lbtc_chain_from_network(net)
    api = api_client(net)
    chain = chain_client(net)
    amount = optional_int("LOCKUP_AMOUNT_SATS", 50_000)
    claim_address = liquid_address("LIQUID_CLAIM_ADDRESS", net)
    refund_address = bitcoin_address("REFUND_ADDRESS", net)
    swap_index, master = swap_keys(net)
    claim_key = master.derive_swap_key(swap_index)
    refund_key = master.derive_swap_key(swap_index + 1)
    preimage = master.derive_preimage(swap_index)

    # Passing the card's hash back is what holds the maker to these terms.
    card = (await api.get_chain_pairs()).pairs.get("BTC", {}).get("L-BTC")
    if card is None:
        raise SystemExit("the maker does not advertise the BTC -> L-BTC chain pair")
    check_limits(amount, card.limits)

    # Returns only a response whose lockup we can refund and whose other leg we
    # can claim, for the amounts the card gives.
    response = await api.create_chain_swap(
        sdk.CreateChainRequest(
            _from=bitcoin,
            to=liquid,
            preimage_hash=preimage.sha256(),
            claim_public_key=claim_key.public(),
            refund_public_key=refund_key.public(),
            user_lock_amount=amount,
            pair_hash=card.hash,
        )
    )
    # Our own chain tips, never the maker's: the L-BTC leg must leave time to
    # claim, and our refund must open only after it.
    sdk.validate_chain_timeout_headroom(
        response,
        bitcoin,
        await chain.bitcoin_tip_height(),
        liquid,
        await chain.liquid_tip_height(),
        MIN_CLAIM_HEADROOM_BLOCKS,
    )
    lockup_script = sdk.SwapScript.from_chain(
        bitcoin, sdk.Side.LOCKUP, response.lockup_details, refund_key.public()
    )
    claim_script = sdk.SwapScript.from_chain(
        liquid, sdk.Side.CLAIM, response.claim_details, claim_key.public()
    )
    saved = save_swap(net, swap_index, response)

    print(f"swap id:      {response.id}")
    print(f"swap indexes: {swap_index} and {swap_index + 1}  (never reuse either)")
    print(f"saved to:     {saved}")
    print(
        f"\nFund exactly {response.lockup_details.amount} sat to:\n"
        f"  {response.lockup_details.lockup_address}\n"
    )
    print("Waiting for the maker to lock the L-BTC.")

    outcome = await wait_for_any(
        api,
        response.id,
        {
            "transaction.server.confirmed",
            "transaction.lockupFailed",
            "transaction.failed",
            "transaction.refunded",
            "swap.expired",
        },
    )
    if outcome != "transaction.server.confirmed":
        # Cooperative first; the script path opens at the lockup's timeout.
        print(f"\n{outcome}: refunding the lockup to {refund_address}")

        def refund_params(cooperative):
            return sdk.SwapTransactionParams(
                output_address=refund_address,
                fee=sdk.Fee.RELATIVE(2.0),
                swap_id=response.id,
                keys=refund_key,
                chain_client=chain,
                boltz_api=api,
                options=sdk.TransactionOptions(
                    cooperative=cooperative, swap_auth=response.swap_auth
                ),
            )

        try:
            refund = await lockup_script.construct_refund(refund_params(True))
        except sdk.Error as error:
            print(f"cooperative refund unavailable ({error}); refunding by script path")
            refund = await lockup_script.construct_refund(refund_params(False))
        print(f"\nrefund broadcast: {await chain.broadcast_tx(refund)}")
        return

    # The claim reveals the preimage, so `construct_claim` checks the maker's
    # lockup on our own chain client first. A cooperative claim also signs the
    # maker's claim of our lockup, which is why it takes the refund key.
    def claim_params(options):
        return sdk.SwapTransactionParams(
            output_address=claim_address,
            fee=sdk.Fee.RELATIVE(0.1),
            swap_id=response.id,
            keys=claim_key,
            chain_client=chain,
            boltz_api=api,
            options=options,
        )

    cooperative = sdk.TransactionOptions(
        cooperative=True,
        swap_auth=response.swap_auth,
        chain_claim=sdk.ChainClaim(keys=refund_key, lockup_script=lockup_script),
    )
    by_script = sdk.TransactionOptions(cooperative=False, swap_auth=response.swap_auth)
    try:
        claim = await claim_script.construct_claim(preimage, claim_params(cooperative))
    except sdk.Error as error:
        print(f"cooperative claim unavailable ({error}); claiming by script path")
        claim = await claim_script.construct_claim(preimage, claim_params(by_script))
    print(f"\nclaim broadcast: {await chain.broadcast_tx(claim)}")

    await wait_for_status(api, response.id, "transaction.claimed")
    print(
        f"\nDone: {response.claim_details.amount} sat of L-BTC claimed to {claim_address}"
    )


if __name__ == "__main__":
    asyncio.run(main())
