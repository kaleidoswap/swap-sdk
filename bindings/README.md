# Bindings

Uniffi bindings for the KaleidoSwap SDK (the Boltz-protocol swap engine).

[UniFFI](https://mozilla.github.io/uniffi-rs/) generates bindings for several
languages from one Rust crate. This crate is the source for two published
surfaces today:

- **Python**, built here as a wheel (below).
- **React Native**, built in [`packages/react-native/`](../packages/react-native/README.md)
  by `uniffi-bindgen-react-native`, which compiles this crate for iOS and
  Android and generates a C++/TypeScript turbo module around it.

Swift and Kotlin come from the same crate and are not wired up yet; they need
build targets and packaging, not new bindings code.

Everything exported here must stay in step with `bindings-wasm/`, the browser
surface. `make check-binding-parity` enforces that.

The [maker/upstream support matrix](../docs/compatibility.md) records deliberate
exceptions. Native `SwapScript.submarine_cooperative_claim` already exists for
compatible upstream servers; KaleidoSwap does not register its required public
claim routes. This differs from a cooperative chain claim through
`construct_claim` and `TransactionOptions.chain_claim`. Raw maker broadcast and
Boltz-shaped BOLT12 client methods remain Rust-only.

## Python

### Installation

#### From PyPI

```bash
pip install kaleidoswap
```

#### From Source

1. **Prerequisites**

   - Rust toolchain (1.70+)
   - Python 3.10+ (matches `requires-python` in `../packages/python/pyproject.toml`)
   - `uv` package manager

2. **Build the bindings**

   ```bash
   cd bindings
   make build-python
   ```

3. **Install the wheel**
   ```bash
   cd ../packages/python/dist
   pip install kaleidoswap-*.whl
   ```

## Development

### Building from Source

The Makefile provides several build targets:

```bash
# Build debug version with Python bindings
make build-debug

# Build release version with Python bindings
make build-release

# Build Python package (wheel)
make build-python

# Build release Python artifacts in a manylinux container
make build-python-manylinux
```

`build-python` uses Maturin's UniFFI backend and creates a correctly
platform-tagged wheel. Use `build-python-manylinux` for Linux release artifacts;
the Maturin manylinux image builds and audits the wheel directly. Set
`MANYLINUX_PLATFORM=linux/arm64` to build the aarch64 variant on a host with
container emulation support.

Build the source distribution separately:

```bash
make build-python-sdist
make inspect-python-artifacts
make smoke-python-wheel
make smoke-python-sdist
```

The sdist contains Rust and Python source and must not contain prebuilt `.so`,
`.dylib`, or `.dll` files. `inspect-python-artifacts` enforces the native wheel
tag, required package contents, and the absence of regtest credentials or
prebuilt libraries in the sdist. The smoke targets create isolated environments,
install the selected archive, and execute a native SDK operation.

### Generated Files

The build process generates:

- `../packages/python/dist/kaleidoswap-*-<platform>.whl` - native wheel
- `../packages/python/dist/kaleidoswap-*.tar.gz` - source distribution

Maturin generates the UniFFI Python module and packages it with the native
library under the `kaleidoswap` package. A platform-independent fallback of
that generated Python glue is committed as
`../packages/python/kaleidoswap/_generated_uniffi.py` and checked for drift. The package
imports it only when Maturin omits its own generated module, which it does for
manylinux wheels; host and sdist builds ship Maturin's glue and never use the
fallback. Native libraries remain uncommitted build artifacts.

### Testing

Tests can be run from the root of the repository with `make test` in the [regtest environment](README.md#testing).
