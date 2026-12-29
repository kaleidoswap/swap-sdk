"""Support shared by the engine-level examples. None of it is part of the SDK."""

import asyncio
import enum
import json
import os
import time

import kaleidoswap as sdk

STATE_DIR = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), "..", "swaps", "advanced"
)

MAKERS = {
    sdk.Network.SIGNET: "https://maker.signet.kaleidoswap.com/v2",
    sdk.Network.REGTEST: "http://localhost:9001/v2",
}
# Signet settles on Mutinynet, never testnet3: the two encode addresses
# identically, so a mismatch raises no error.
BITCOIN_ESPLORAS = {
    sdk.Network.SIGNET: "https://esplora.mutinynet.kaleidoswap.com",
    sdk.Network.REGTEST: "http://localhost:4002/api",
}
# Liquid has no signet: the L-BTC side of a signet swap is Liquid testnet.
LIQUID_ESPLORAS = {
    sdk.Network.SIGNET: "https://blockstream.info/liquidtestnet/api",
    sdk.Network.REGTEST: "http://localhost:4003/api",
}
BITCOIN_PREFIXES = {
    sdk.Network.SIGNET: ("tb1", "m", "n", "2"),
    sdk.Network.REGTEST: ("bcrt1", "m", "n", "2"),
}
LIQUID_PREFIXES = {
    sdk.Network.SIGNET: ("tlq1", "tex1", "vjT", "vjU"),
    sdk.Network.REGTEST: ("el1", "ert1"),
}

# Terminal non-success states; without them a failure polls until the timeout.
FAILURE_STATES = {
    "swap.expired",
    "transaction.lockupFailed",
    "invoice.failedToPay",
    "invoice.expired",
    "transaction.failed",
    "transaction.refunded",
}


def required_env(name: str) -> str:
    value = os.environ.get(name)
    if not value:
        raise SystemExit(f"{name} must be set")
    return value


def optional_int(name: str, default: int) -> int:
    value = os.environ.get(name)
    if not value:
        return default
    if not value.isdecimal():
        raise SystemExit(f"{name}={value} is not an unsigned integer")
    return int(value)


def network() -> sdk.Network:
    """`KALEIDO_NETWORK`: `signet`, the live KaleidoSwap maker, or `regtest`,
    this repository's harness."""
    value = os.environ.get("KALEIDO_NETWORK", "signet")
    if value not in ("signet", "regtest"):
        raise SystemExit(
            f'KALEIDO_NETWORK={value}: these examples run against "signet" (the live '
            'KaleidoSwap maker) or "regtest" (this repository\'s harness)'
        )
    return sdk.Network[value.upper()]


def maker_url(net: sdk.Network) -> str:
    return os.environ.get("KALEIDO_MAKER_URL", MAKERS[net])


def api_client(net: sdk.Network) -> sdk.SwapClient:
    return sdk.SwapClient(maker_url(net), 30)


def chain_client(net: sdk.Network) -> sdk.ChainClient:
    """Our own view of both chains, independent of the maker."""

    def esplora(name: str, default: str) -> sdk.ClientConnection:
        return sdk.ClientConnection.ESPLORA(
            sdk.EsploraBuilder(url=os.environ.get(name, default), timeout=30)
        )

    return sdk.ChainClient(
        sdk.ClientConfig(
            network=net,
            bitcoin=esplora("BITCOIN_ESPLORA_URL", BITCOIN_ESPLORAS[net]),
            liquid=esplora("LIQUID_ESPLORA_URL", LIQUID_ESPLORAS[net]),
        )
    )


def swap_keys(net: sdk.Network) -> tuple[int, sdk.SwapMasterKey]:
    """The swap index and the master key. One BIP85 child per swap: reusing an
    index reuses claim and refund material."""
    master = sdk.SwapMasterKey.from_swap_mnemonic(
        required_env("KALEIDO_SWAP_MNEMONIC"), None, net
    )
    return optional_int("KALEIDO_SWAP_INDEX", 0), master


def _address(name: str, net: sdk.Network, chain: str, prefixes: tuple) -> str:
    # The binding exposes no address parser, and the spend that would reject a
    # bad one comes after the payment. A prefix check is not validation, but it
    # catches an address of another network.
    address = required_env(name)
    if not address.startswith(prefixes):
        raise SystemExit(
            f"{name}={address} does not look like a {net.name.lower()} {chain} "
            f"address (expected one of {', '.join(prefixes)})"
        )
    return address


def bitcoin_address(name: str, net: sdk.Network) -> str:
    return _address(name, net, "Bitcoin", BITCOIN_PREFIXES[net])


def liquid_address(name: str, net: sdk.Network) -> str:
    return _address(name, net, "Liquid", LIQUID_PREFIXES[net])


def check_limits(amount: int, limits) -> None:
    if not limits.minimal <= amount <= limits.maximal:
        raise SystemExit(
            f"{amount} is outside the pair limits {limits.minimal}-{limits.maximal}"
        )


def _plain(value):
    if isinstance(value, enum.Enum):
        return value.name
    if isinstance(value, (list, tuple)):
        return [_plain(item) for item in value]
    if hasattr(value, "__dict__"):
        return {key: _plain(item) for key, item in vars(value).items()}
    return value


def save_swap(net: sdk.Network, swap_index: int, response) -> str:
    """Write a create response to `examples/swaps/advanced/<id>.json`, readable
    by the owner only, and return the path.

    It carries the swap's `swap_auth`, which is issued once and which a
    cooperative refund or claim needs. Call it before any money moves, and
    never log the response.
    """
    os.makedirs(STATE_DIR, exist_ok=True)
    path = os.path.normpath(os.path.join(STATE_DIR, f"{response.id}.json"))
    record = {
        "swapIndex": swap_index,
        "makerUrl": maker_url(net),
        "response": _plain(response),
    }
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as file:
        json.dump(record, file, indent=2)
    return path


async def wait_for_any(api: sdk.SwapClient, swap_id: str, targets: set[str]) -> str:
    """Poll until the swap reaches one of `targets` and return it, printing each
    status change. A failure status that is not a target raises. Production
    wants `SwapClient.ws()`."""
    deadline = time.monotonic() + optional_int("KALEIDO_WAIT_TIMEOUT_SECS", 3600)
    previous = ""
    while True:
        status = (await api.get_swap(swap_id)).status
        if status != previous:
            print(f"status: {status}")
            previous = status
        if status in targets:
            return status
        if status in FAILURE_STATES:
            raise SystemExit(f"swap {swap_id} entered terminal failure status {status}")
        if time.monotonic() >= deadline:
            raise SystemExit(f"timed out waiting for {targets}; last was {previous}")
        await asyncio.sleep(2)


async def wait_for_status(api: sdk.SwapClient, swap_id: str, target: str) -> None:
    await wait_for_any(api, swap_id, {target})


async def wait_for_file(path: str) -> None:
    deadline = time.monotonic() + optional_int("KALEIDO_WAIT_TIMEOUT_SECS", 3600)
    while not os.path.isfile(path):
        if time.monotonic() >= deadline:
            raise SystemExit(f"timed out waiting for wallet response {path}")
        await asyncio.sleep(2)
