//! WebAssembly bindings for the KaleidoSwap SDK.
//!
//! Exposes the Boltz swap surface and the swap key-management surface to
//! JavaScript/TypeScript via `wasm-bindgen`. Request/response values cross to JS
//! as plain objects through `serde-wasm-bindgen`; swap DTO declarations are
//! generated from their Rust/serde definitions and embedded below.
//!
//! Build with `wasm-pack build` (see `make wasm-pack-build`), which emits a JS
//! package with generated `.d.ts` under `bindings-wasm/pkg/`.

mod atomic;
mod boltz;
mod convert;
mod corridor;
mod kaleidoswap;
mod lnurl;
mod network;
mod rgb_onchain;
mod swap;
mod util;

use wasm_bindgen::prelude::*;

// Public DTO declarations share the same serde-derived source as native Rust.
#[wasm_bindgen(typescript_custom_section)]
const SWAP_TYPES: &str = include_str!("swap_types.ts");
