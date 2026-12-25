//! Browser functions that more than one page uses.

#[cfg(target_arch = "wasm32")]
use r3v3rs3_api::i18n::Locale;
use wasm_bindgen::{JsCast, JsValue};

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(module = "/js/webauthn.js")]
extern "C" {
    #[wasm_bindgen(js_name = isWebAuthnSupported)]
    pub fn is_web_authn_supported() -> bool;
}

#[cfg(not(target_arch = "wasm32"))]
pub fn is_web_authn_supported() -> bool {
    false
}

/// The message of a browser passkey error. An error without a message gets the translated one.
#[cfg(target_arch = "wasm32")]
pub fn js_error_message(locale: Locale, err: JsValue) -> String {
    if let Some(s) = err.as_string() {
        return s;
    }
    if let Ok(msg) = js_sys::Reflect::get(&err, &JsValue::from_str("message"))
        && let Some(s) = msg.as_string()
    {
        return s;
    }
    locale.t("accounts.passkey_failed").to_string()
}

pub fn copy_to_clipboard(text: &str) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Ok(nav) = js_sys::Reflect::get(&window, &JsValue::from_str("navigator")) else {
        return;
    };
    let Ok(cb) = js_sys::Reflect::get(&nav, &JsValue::from_str("clipboard")) else {
        return;
    };
    let Ok(write) = js_sys::Reflect::get(&cb, &JsValue::from_str("writeText")) else {
        return;
    };
    if let Ok(func) = write.dyn_into::<js_sys::Function>() {
        let _ = func.call1(&cb, &JsValue::from_str(text));
    }
}
