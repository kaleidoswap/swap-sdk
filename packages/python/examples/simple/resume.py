"""Pick up every swap the store still holds: claim what is claimable, refund
what is refundable, then follow the rest to the end. Run it after a crash, or
at startup before anything else.

    KALEIDO_SWAP_MNEMONIC="…12 words…" python examples/simple/resume.py
"""

import asyncio
import os
import sys

import kaleidoswap as sdk

NETWORK = sdk.Network.SIGNET
# The store keeps every swap until it ends: claim and refund material, and the
# maker's swap_auth. It is gitignored; treat it as secret.
STORE = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "..", "swaps", "simple"
)


class PrintPhases(sdk.PhaseListener):
    def __init__(self, swap_id):
        self.swap_id = swap_id

    def on_phase(self, phase):
        print(f"{self.swap_id}: {phase.name.lower()}")


async def follow(swap):
    try:
        await swap.watch(PrintPhases(swap.id()))
        return True
    except sdk.Error.Swap as error:
        print(f"{swap.id()}: {error}", file=sys.stderr)
        return False


async def main():
    os.makedirs(STORE, exist_ok=True)
    kaleido = sdk.KaleidoSwap(
        sdk.KaleidoSwapOptions(
            network=NETWORK,
            store=sdk.FileStore(STORE),
            signer=sdk.MnemonicSigner(
                os.environ["KALEIDO_SWAP_MNEMONIC"], None, NETWORK
            ),
        )
    )

    report = await kaleido.resume()
    for record in report.settled:
        print(f"{record.id}: settled")
    for record in report.refunded:
        print(f"{record.id}: refunded")
    for record in report.failed:
        print(f"{record.id}: failed", file=sys.stderr)
    for failure in report.errors:
        print(f"{failure.id}: {failure.code}: {failure.message}", file=sys.stderr)

    # A swap still in flight moves only while something watches it.
    followed = await asyncio.gather(*(follow(swap) for swap in report.resumed))

    if report.failed or report.errors or not all(followed):
        raise SystemExit(1)


if __name__ == "__main__":
    asyncio.run(main())
