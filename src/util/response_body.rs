use crate::error::Error;

fn body_too_large(label: &str, limit: usize) -> Error {
    Error::Protocol(format!(
        "{label} response body exceeds the {limit}-byte limit"
    ))
}

fn ensure_content_length(
    content_length: Option<u64>,
    limit: usize,
    label: &str,
) -> Result<(), Error> {
    if content_length.is_some_and(|length| length > limit as u64) {
        return Err(body_too_large(label, limit));
    }
    Ok(())
}

fn checked_body_len(
    current: usize,
    incoming: usize,
    limit: usize,
    label: &str,
) -> Result<usize, Error> {
    if incoming > limit.saturating_sub(current) {
        return Err(body_too_large(label, limit));
    }
    Ok(current + incoming)
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) async fn reqwest_bytes(
    mut response: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>, Error> {
    let content_length = response.content_length();
    ensure_content_length(content_length, limit, label)?;

    let capacity = content_length
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or(0);
    let mut body = Vec::with_capacity(capacity);
    while let Some(chunk) = response.chunk().await? {
        checked_body_len(body.len(), chunk.len(), limit, label)?;
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// In the browser reqwest reads the body whole, so a response that declares no
/// length is measured only once read.
#[cfg(all(feature = "esplora", target_arch = "wasm32", target_os = "unknown"))]
pub(crate) async fn reqwest_bytes(
    response: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>, Error> {
    ensure_content_length(response.content_length(), limit, label)?;
    let body = response.bytes().await?;
    checked_body_len(0, body.len(), limit, label)?;
    Ok(body.to_vec())
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) async fn reqwest_text(
    response: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<String, Error> {
    let body = reqwest_bytes(response, limit, label).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) async fn browser_text(
    response: &web_sys::Response,
    limit: usize,
    label: &str,
    failure: impl Fn(wasm_bindgen::JsValue) -> Error,
) -> Result<String, Error> {
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::JsFuture;

    let content_length = response
        .headers()
        .get("content-length")
        .map_err(&failure)?
        .and_then(|length| length.parse::<u64>().ok());
    ensure_content_length(content_length, limit, label)?;

    let Some(stream) = response.body() else {
        return Ok(String::new());
    };
    let get_reader = js_sys::Reflect::get(&stream, &JsValue::from_str("getReader"))
        .map_err(&failure)?
        .dyn_into::<js_sys::Function>()
        .map_err(&failure)?;
    let reader = get_reader.call0(&stream).map_err(&failure)?;
    let read = js_sys::Reflect::get(&reader, &JsValue::from_str("read"))
        .map_err(&failure)?
        .dyn_into::<js_sys::Function>()
        .map_err(&failure)?;

    let mut body = Vec::with_capacity(content_length.unwrap_or(0) as usize);
    loop {
        let promise = read
            .call0(&reader)
            .map_err(&failure)?
            .dyn_into::<js_sys::Promise>()
            .map_err(&failure)?;
        let result = JsFuture::from(promise).await.map_err(&failure)?;
        let done = js_sys::Reflect::get(&result, &JsValue::from_str("done"))
            .map_err(&failure)?
            .as_bool()
            .ok_or_else(|| Error::Protocol(format!("{label} response stream is invalid")))?;
        if done {
            break;
        }
        let chunk = js_sys::Reflect::get(&result, &JsValue::from_str("value"))
            .map_err(&failure)?
            .dyn_into::<js_sys::Uint8Array>()
            .map_err(|_| Error::Protocol(format!("{label} response stream is not bytes")))?;
        let old_len = body.len();
        let new_len = checked_body_len(old_len, chunk.length() as usize, limit, label)?;
        body.resize(new_len, 0);
        chunk.copy_to(&mut body[old_len..]);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_length_accepts_the_limit_and_rejects_more() {
        assert!(ensure_content_length(Some(8), 8, "test").is_ok());
        assert!(ensure_content_length(None, 8, "test").is_ok());
        assert!(ensure_content_length(Some(9), 8, "test").is_err());
    }

    #[test]
    fn chunk_accounting_rejects_growth_past_the_limit() {
        assert_eq!(checked_body_len(3, 5, 8, "test").unwrap(), 8);
        assert!(checked_body_len(8, 1, 8, "test").is_err());
        assert!(checked_body_len(usize::MAX, 1, 8, "test").is_err());
    }
}
