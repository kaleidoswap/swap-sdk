"""What the maker will trade right now, and on what terms. No keys, no funds,
no configuration: run it first.

    python examples/advanced/pairs.py
"""

import asyncio

from common import api_client, network


def show(title, pairs, miner_fee):
    print(f"\n{title}")
    rows = [
        (source, to, card) for source, tos in pairs.items() for to, card in tos.items()
    ]
    if not rows:
        print("  (none advertised)")
    for source, to, card in rows:
        # Base units of the asset you send: sats for BTC and L-BTC, not L-USDT.
        unit = "sat" if source in ("BTC", "L-BTC") else f"{source} units"
        print(
            f"  {f'{source} -> {to}':<16} {card.limits.minimal}-{card.limits.maximal} {unit}  "
            f"fee {card.fees.percentage}% + {miner_fee(card.fees.miner_fees)}  "
            f"hash {card.hash[:12]}…"
        )


async def main():
    api = api_client(network())
    submarine, reverse, chain = await asyncio.gather(
        api.get_submarine_pairs(), api.get_reverse_pairs(), api.get_chain_pairs()
    )
    show(
        "SUBMARINE  (you send the first leg, the maker pays a Lightning invoice)",
        submarine.pairs,
        lambda fees: fees,
    )
    show(
        "REVERSE    (you pay a Lightning invoice, the maker sends the second leg)",
        reverse.pairs,
        lambda fees: fees.lockup + fees.claim,
    )
    show(
        "CHAIN      (you send the first leg on chain, the maker sends the second)",
        chain.pairs,
        lambda fees: fees.server + fees.user.lockup + fees.user.claim,
    )
    print("\nARKD is quoted over the Intents corridor, not here: see corridor.py.")


if __name__ == "__main__":
    asyncio.run(main())
