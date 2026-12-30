"""On-chain RGB swaps are reachable by their name and by the one it replaced.

The package resolves the old names at import time (`_deprecated.py`). This
script runs against the raw glue the harness generates, so it loads that module
by path and applies it the way the package `__init__` does.
"""

import asyncio
import importlib.util
import inspect
import sys
import warnings
from pathlib import Path

import kaleidoswap as sdk

DEPRECATED = (
    Path(__file__).resolve().parents[3]
    / "packages/python/kaleidoswap"
    / "_deprecated.py"
)
spec = importlib.util.spec_from_file_location("_deprecated", DEPRECATED)
deprecated = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = deprecated
spec.loader.exec_module(deprecated)
deprecated.deprecate_renamed_methods(sdk.SwapClient)


def warned(call):
    """`call()`'s value, once it has raised exactly one DeprecationWarning."""
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        value = call()
    assert [w.category for w in caught] == [DeprecationWarning], caught
    return value


for old, new in deprecated.TYPES.items():
    assert warned(lambda: deprecated.renamed_type(sdk, old)) is getattr(sdk, new)

try:
    deprecated.renamed_type(sdk, "AtomicNothing")
except AttributeError as error:
    assert "AtomicNothing" in str(error)
else:
    raise AssertionError("an unknown name must stay an AttributeError")

for old, new in deprecated.METHODS.items():
    before, after = getattr(sdk.SwapClient, old), getattr(sdk.SwapClient, new)
    assert inspect.signature(before) == inspect.signature(after)


async def main():
    # Nothing listens here, so both names must get as far as the same request.
    client = sdk.SwapClient("http://127.0.0.1:1/v2", None)
    for call in (client.rgb_onchain_pairs, lambda: warned(client.get_atomic_pairs)):
        try:
            await call()
        except sdk.Error:
            pass
        else:
            raise AssertionError("no maker is listening")


asyncio.run(main())
