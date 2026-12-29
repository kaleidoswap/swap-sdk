"""The names the on-chain RGB swaps had before 0.21.0.

Every swap in this SDK is atomic, so ``Atomic`` did not say which kind these
were. UniFFI cannot alias a type, so the old names are resolved here, with a
``DeprecationWarning`` that names the replacement. Delete this module, its use
in ``__init__.py`` and ``bindings/src/atomic.rs`` to remove them.
"""

import functools
import warnings

#: Old type name -> new type name.
TYPES = {
    f"Atomic{name}": f"RgbOnchain{name}"
    for name in (
        "AmountDirection",
        "Completion",
        "Outpoint",
        "Pair",
        "PairFees",
        "PairLimits",
        "Proposal",
        "Quote",
        "QuoteExpectations",
        "QuoteRequest",
        "SwapState",
        "SwapStatus",
    )
}

#: Old ``SwapClient`` method -> new method.
METHODS = {
    "get_atomic_pairs": "rgb_onchain_pairs",
    "atomic_quote": "rgb_onchain_quote",
    "atomic_request": "rgb_onchain_request",
    "atomic_complete": "rgb_onchain_complete",
    "get_atomic_swap": "rgb_onchain_swap",
}


def _warn(old, new, stacklevel):
    warnings.warn(
        f"{old} was renamed to {new} in kaleidoswap 0.21.0",
        DeprecationWarning,
        stacklevel=stacklevel,
    )


def renamed_type(glue, name):
    """The type ``name`` was renamed to, for a module ``__getattr__``."""
    new = TYPES.get(name)
    if new is None:
        raise AttributeError(f"module 'kaleidoswap' has no attribute {name!r}")
    # The caller is above this function and the module's `__getattr__`.
    _warn(name, new, stacklevel=4)
    return getattr(glue, new)


def _renamed_method(client, old, new):
    method = getattr(client, new)

    @functools.wraps(method)
    def call(self, *args, **kwargs):
        _warn(f"SwapClient.{old}", f"SwapClient.{new}", stacklevel=3)
        return method(self, *args, **kwargs)

    call.__name__ = old
    return call


def deprecate_renamed_methods(client):
    """Make the old methods of ``client`` warn before they forward."""
    for old, new in METHODS.items():
        setattr(client, old, _renamed_method(client, old, new))
