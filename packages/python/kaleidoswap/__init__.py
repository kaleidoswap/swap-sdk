"""KaleidoSwap SDK Python bindings."""

from importlib.metadata import PackageNotFoundError, version as _distribution_version

try:
    __version__ = _distribution_version("kaleidoswap")
except PackageNotFoundError:  # running from a source tree, not an install
    __version__ = "0+unknown"

try:
    from .kaleidoswap import Preimage as _preimage_probe  # noqa: F401
except ImportError:
    # Maturin omits its generated Python glue from manylinux wheels while
    # still packaging the native library in this subdirectory. Measured with
    # Maturin 1.14.1: the manylinux_2_28 wheel ships the .so but no
    # <pkg>/<pkg>/<pkg>.py, so this fallback is load-bearing there. The host
    # (macOS/Windows) and sdist-rebuild paths do include Maturin's own glue and
    # never reach this branch — verify before assuming this is dead code.
    from . import _generated_uniffi as _glue
    from ._generated_uniffi import *  # noqa: F403
else:
    from . import kaleidoswap as _glue
    from .kaleidoswap import *  # noqa: F403

from ._redact import redact_secret_fields as _redact_secret_fields

# Whichever glue loaded, its records print `swap_auth` and `blinding_key`
# verbatim; the Rust `Debug` impls do not, and neither may `str()` here.
_redact_secret_fields(_glue)

from ._deprecated import (  # noqa: E402
    deprecate_renamed_methods as _deprecate_renamed_methods,
    renamed_type as _renamed_type,
)

_deprecate_renamed_methods(_glue.SwapClient)


def __getattr__(name):
    return _renamed_type(_glue, name)
