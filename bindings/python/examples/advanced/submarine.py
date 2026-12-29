"""Submarine swap with the engine: on-chain BTC -> a Lightning invoice.

You lock bitcoin, the maker pays the invoice and claims the lockup. Every step
is the caller's: pin the pair card, create, persist, fund, and refund if the
maker cannot pay. The SDK owns no wallet, so it prints what to fund.
../simple/submarine.py is the same swap through `KaleidoSwap`.

    KALEIDO_SWAP_MNEMONIC="…12 words…" BOLT11_INVOICE="lntbs…" \\
    REFUND_ADDRESS="tb1…" python examples/advanced/submarine.py
"""

import asyncio

import kaleidoswap as sdk

from common import (
    api_client,
    bitcoin_address,
    chain_client,
    network,
    required_env,
    save_swap,
    swap_keys,
    wait_for_any,
)


async def main():
    net = network()
    bitcoin = sdk.btc_chain_from_network(net)
    api = api_client(net)
    chain = chain_client(net)
    invoice = required_env("BOLT11_INVOICE")
    refund_address = bitcoin_address("REFUND_ADDRESS", net)
    swap_index, master = swap_keys(net)
    refund_key = master.derive_swap_key(swap_index)

    # Passing the card's hash back is what holds the maker to these terms.
    card = (await api.get_submarine_pairs()).pairs.get("BTC", {}).get("BTC")
    if card is None:
        raise SystemExit("the maker does not advertise the BTC -> BTC submarine pair")

    # Returns only a response that matches the invoice, the card and our own
    # refund key: a lockup we could not refund fails here, before funding.
    response = await api.create_swap(
        sdk.CreateSubmarineRequest(
            _from=bitcoin,
            to=bitcoin,
            invoice=invoice,
            refund_public_key=refund_key.public(),
            pair_hash=card.hash,
        )
    )
    script = sdk.SwapScript.from_submarine(bitcoin, response, refund_key.public())
    saved = save_swap(net, swap_index, response)

    print(f"swap id:    {response.id}")
    print(f"swap index: {swap_index}  (never reuse it)")
    print(f"saved to:   {saved}")
    print(f"\nFund exactly {response.expected_amount} sat to:\n  {response.address}\n")
    if not response.accept_zero_conf:
        print("The maker waits for a confirmation before paying the invoice.")

    outcome = await wait_for_any(
        api,
        response.id,
        {
            "transaction.claimed",
            "invoice.failedToPay",
            "transaction.lockupFailed",
            "swap.expired",
        },
    )
    if outcome == "transaction.claimed":
        print("\nDone: the invoice was paid and the lockup claimed.")
        return

    # The maker could not pay: take the lockup back. Cooperative first, the
    # maker co-signing so there is no timelock to wait out.
    print(f"\n{outcome}: refunding the lockup to {refund_address}")

    def params(cooperative):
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
        refund = await script.construct_refund(params(True))
    except sdk.Error as error:
        # The script path needs nothing from the maker, but opens only at the
        # lockup's timeout. Until then the broadcast is refused.
        print(f"cooperative refund unavailable ({error}); refunding by script path")
        refund = await script.construct_refund(params(False))
    print(f"\nrefund broadcast: {await chain.broadcast_tx(refund)}")


if __name__ == "__main__":
    asyncio.run(main())
