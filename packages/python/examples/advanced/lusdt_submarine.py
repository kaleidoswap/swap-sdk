"""L-USDT on Liquid -> a BTC Lightning invoice.

The same steps as submarine.py, with the asset pinned: `LUSDT_ASSET_ID` says
which asset is L-USDT, and the maker's pair card is only cross-checked against
it.

    KALEIDO_SWAP_MNEMONIC="…12 words…" LUSDT_ASSET_ID="<asset id>" \\
    BOLT11_INVOICE="lntbs…" python examples/advanced/lusdt_submarine.py
"""

import asyncio

import kaleidoswap as sdk

from common import (
    api_client,
    network,
    required_env,
    save_swap,
    swap_keys,
    wait_for_status,
)


async def main():
    net = network()
    api = api_client(net)
    invoice = required_env("BOLT11_INVOICE")
    swap_index, master = swap_keys(net)
    refund_key = master.derive_swap_key(swap_index)

    # Passing the card's hash back is what holds the maker to these terms.
    card = (await api.get_submarine_pairs()).pairs.get("L-USDT", {}).get("BTC")
    if card is None:
        raise SystemExit(
            "the maker does not advertise the L-USDT -> BTC submarine pair"
        )

    # Returns only a response that matches the invoice, the card, our refund
    # key and the pinned asset. The maker does not get to say which asset is
    # L-USDT.
    response = await api.create_swap(
        sdk.CreateSubmarineRequest(
            _from=sdk.lbtc_chain_from_network(net),
            to=sdk.btc_chain_from_network(net),
            from_currency=sdk.Currency.L_USDT,
            to_currency=sdk.Currency.BTC,
            invoice=invoice,
            refund_public_key=refund_key.public(),
            pair_hash=card.hash,
            lusdt_asset_id=required_env("LUSDT_ASSET_ID"),
        )
    )
    saved = save_swap(net, swap_index, response)

    print(f"swap id:         {response.id}")
    print(f"swap index:      {swap_index}  (never reuse it)")
    print(f"saved to:        {saved}")
    print(f"L-USDT asset:    {response.asset_id}")
    print(f"L-BTC fee asset: {response.fee_asset_id}")
    print(
        f"\nFund exactly {response.expected_amount} units of that L-USDT asset to:\n"
        f"  {response.address}\n"
    )
    print("Your Liquid wallet pays the funding transaction's fee in L-BTC.")

    # If the maker cannot pay, the same key refunds the lockup after its
    # timeout through `SwapScript.prepare_liquid_refund`.
    await wait_for_status(api, response.id, "transaction.claimed")
    print("\nDone: the invoice was paid and the lockup claimed.")


if __name__ == "__main__":
    asyncio.run(main())
