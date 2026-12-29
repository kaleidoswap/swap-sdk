//! Values and errors crossing the JS boundary: serde conversion, raw argument
//! types, and the coded `Error` every rejection carries.

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "CreateSubmarineRequest")]
    pub type CreateSubmarineRequestJs;
    #[wasm_bindgen(typescript_type = "CreateReverseRequest")]
    pub type CreateReverseRequestJs;
    #[wasm_bindgen(typescript_type = "CreateChainRequest")]
    pub type CreateChainRequestJs;
    #[wasm_bindgen(typescript_type = "CreateSubmarineResponse")]
    pub type CreateSubmarineResponseJs;
    #[wasm_bindgen(typescript_type = "CreateReverseResponse")]
    pub type CreateReverseResponseJs;
    #[wasm_bindgen(typescript_type = "CreateChainResponse")]
    pub type CreateChainResponseJs;
    #[wasm_bindgen(typescript_type = "GetSwapResponse")]
    pub type GetSwapResponseJs;
    #[wasm_bindgen(typescript_type = "SwapRestoreResponse[]")]
    pub type SwapRestoreResponsesJs;
    #[wasm_bindgen(typescript_type = "SwapRestoreIndexResponse")]
    pub type SwapRestoreIndexResponseJs;
    #[wasm_bindgen(typescript_type = "RgbLockConsignment")]
    pub type RgbLockConsignmentJs;
    #[wasm_bindgen(typescript_type = "MakerQuoteRequest")]
    pub type MakerQuoteRequestJs;
    #[wasm_bindgen(typescript_type = "MakerQuoteResponse")]
    pub type MakerQuoteResponseJs;
}

pub(crate) fn to_typed_js<T: serde::Serialize, J: JsCast>(value: &T) -> Result<J, JsValue> {
    Ok(to_js(value)?.unchecked_into())
}

// ---- Errors -----------------------------------------------------------------
//
// Every rejection produced after an argument reaches Rust is a JS `Error`
// carrying a stable `code`, never a bare string. Values rejected earlier by
// wasm-bindgen's generated ABI glue (for example a Number supplied for a `u64` /
// JS `bigint`) remain native JavaScript errors and do not carry this code.

/// Code for input these bindings reject before, or instead of, reaching the core
/// SDK: a mistyped argument, an unparseable hex/enum value, or a request object
/// serde could not deserialize. Core failures keep their own code ([`core_err`]).
pub(crate) const INVALID_ARGUMENT: &str = "InvalidArgument";

/// Code for a failure on our side of the boundary rather than the caller's.
pub(crate) const INTERNAL: &str = "Internal";

/// Tag an `Error` with the `code` callers branch on, mirroring it into `name` so
/// the code is visible in a stringified error too.
pub(crate) fn set_code(error: &js_sys::Error, code: &str) {
    error.set_name(code);
    let _ = js_sys::Reflect::set(
        error.as_ref(),
        &JsValue::from_str("code"),
        &JsValue::from_str(code),
    );
}

pub(crate) fn coded_err(code: &str, message: &str) -> JsValue {
    let error = js_sys::Error::new(message);
    set_code(&error, code);
    error.into()
}

/// The caller's input is unusable. The message names the offending argument or
/// field, so the rejection is actionable without reading SDK source.
pub(crate) fn arg_err<E: std::fmt::Display>(e: E) -> JsValue {
    coded_err(INVALID_ARGUMENT, &e.to_string())
}

/// Something failed on our side of the boundary — not the caller's input.
pub(crate) fn internal_err<E: std::fmt::Display>(e: E) -> JsValue {
    coded_err(INTERNAL, &e.to_string())
}

/// A failure on our side of the boundary, from a `JsValue` that is already an
/// exception rather than a `Display` value.
pub(crate) fn internal_err_js(_: JsValue) -> JsValue {
    coded_err(INTERNAL, "reading the options object threw")
}

/// `rgb_contract_id` to `rgbContractId`, for every snake_case word in `message`.
fn camel_case_fields(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();
    while let Some(c) = chars.next() {
        let joins_words = c == '_'
            && out.ends_with(|p: char| p.is_ascii_lowercase())
            && chars.peek().is_some_and(char::is_ascii_lowercase);
        if joins_words {
            out.extend(chars.next().map(|next| next.to_ascii_uppercase()));
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn core_err(e: ::kaleidoswap::error::Error) -> JsValue {
    let message = match &e {
        // The core names request fields as Rust does; JS callers know the same
        // fields by their camelCase serde names.
        ::kaleidoswap::error::Error::InvalidArgument(message) => camel_case_fields(message),
        _ => e.message(),
    };
    let error = js_sys::Error::new(&message);
    set_code(&error, &e.name());
    error.into()
}

pub(crate) fn to_js<T: serde::Serialize>(v: &T) -> Result<JsValue, JsValue> {
    // Serialize 64-bit integers as JS BigInt so u64 amounts cross the boundary
    // losslessly instead of being rounded through an f64. This matches
    // wasm-bindgen's own u64 <-> bigint mapping in direct signatures;
    // deserialization (from_js) accepts both Number and BigInt, so request
    // objects may use either.
    //
    // Serialize Rust maps as plain JS objects rather than `Map`. Without this,
    // the JS shape of a response follows the Rust type that produced it —
    // structs become objects, `HashMap`s become `Map`s — so one response changes
    // access style partway down. The pairs and nodes responses are a struct
    // wrapping a `HashMap<String, _>`, which made `pairs.BTC` a property read
    // while `pairs.BTC["L-BTC"]` was silently `undefined` and needed `.get()`.
    // Every map crossing this boundary is keyed by `String`, so no key is lost in
    // the conversion, and one uniform object shape is what this crate's docs and
    // the hand-written TS types on top of it already declare.
    let ser = serde_wasm_bindgen::Serializer::new()
        .serialize_large_number_types_as_bigints(true)
        .serialize_maps_as_objects(true);
    v.serialize(&ser).map_err(internal_err)
}

pub(crate) fn from_js<T: serde::de::DeserializeOwned>(v: JsValue) -> Result<T, JsValue> {
    serde_wasm_bindgen::from_value(v).map_err(|e| {
        // serde-wasm-bindgen's error already *is* a JS `Error` naming the missing
        // or mistyped field. Tag that object in place; converting it through
        // `Display` instead would fold its own "Error: " prefix into the message.
        let value: JsValue = e.into();
        if let Some(error) = value.dyn_ref::<js_sys::Error>() {
            set_code(error, INVALID_ARGUMENT);
            return value;
        }
        arg_err(format!("{value:?}"))
    })
}

// ---- String arguments -------------------------------------------------------

#[wasm_bindgen]
extern "C" {
    /// A `string` argument taken as an unconverted JS value.
    ///
    /// wasm-bindgen marshals a `String` parameter in its generated JS glue,
    /// *before* any Rust code runs: `passStringToWasm0` reads `arg.length` and
    /// `arg.charCodeAt` and hands the result to the wasm allocator. Given a
    /// non-string — the usual cause being arguments passed in the wrong order —
    /// that computes a bogus length and traps inside the allocator with
    /// `RuntimeError: memory access out of bounds`, which tells the caller
    /// nothing and cannot be caught as an `Error`.
    ///
    /// Taking the value as an extern type instead passes it through untouched
    /// (`addHeapObject`), so [`str_arg`] can reject it by name. `typescript_type`
    /// keeps the generated `.d.ts` signature `string`, and the type itself is not
    /// emitted into the TS surface.
    #[wasm_bindgen(typescript_type = "string")]
    pub type StringArg;
    /// Keep local collateral caps as raw JS values until range validation.
    #[wasm_bindgen(typescript_type = "bigint")]
    pub type BigIntArg;
    /// Transaction encoding is independent of the network used to broadcast.
    #[wasm_bindgen(typescript_type = "\"bitcoin\" | \"liquid\"")]
    pub type TransactionChainArg;
}

/// Convert a required string argument, naming it if it is not a string.
pub(crate) fn str_arg(v: StringArg, param: &str) -> Result<String, JsValue> {
    JsValue::from(v)
        .as_string()
        .ok_or_else(|| arg_err(format!("argument `{param}` must be a string")))
}

/// Convert an optional string argument. `null`/`undefined` stay `None`.
pub(crate) fn opt_str_arg(v: Option<StringArg>, param: &str) -> Result<Option<String>, JsValue> {
    v.map(|v| str_arg(v, param)).transpose()
}

pub(crate) fn opt_u64_arg(v: Option<BigIntArg>, param: &str) -> Result<Option<u64>, JsValue> {
    v.map(|v| {
        let invalid = || {
            arg_err(format!(
                "argument `{param}` must be a nonnegative bigint within 64 bits"
            ))
        };
        let value = JsValue::from(v)
            .dyn_into::<js_sys::BigInt>()
            .map_err(|_| invalid())?;
        u64::try_from(value).map_err(|_| invalid())
    })
    .transpose()
}
