//! Nub N-API addon: data-format parsers + the in-process TS/JSX transpiler,
//! exposed to the JS preload.
//!
//! The parser functions take a source string and return the JavaScript expression
//! that recreates the parsed value. The [`transform`](transform::transform)
//! function transpiles TS/JSX, mirroring `oxc-transform@0.140.0`'s `transformSync`
//! for byte-for-byte emit parity.

// `collapsible_if` fires on intentional nested `if let { if let }` sites;
// collapsing every site is cosmetic churn, so allow it.
#![allow(clippy::collapsible_if)]

// Every exported function carries `#[napi(catch_unwind)]`. `panic = "unwind"` alone
// does not turn a panic into a JavaScript error: napi-rs only catches one where
// that attribute asks it to, and without it the unwind finds no handler on its way
// out of the N-API callback and aborts the host process.
mod cache;
mod cjs;
mod detect;
mod factory;
mod resolve;
mod threadpool;
mod transform;
mod tsconfig;

use napi_derive::napi;

pub use cache::transform_cached;
pub use detect::detect_module_info;
pub use factory::{commonjs_imports, module_factory};
pub use resolve::resolve_ts;
pub use threadpool::on_first_loop_turn;
pub use threadpool::warm_threadpool;
pub use transform::transform;
pub use tsconfig::load_tsconfig;

/// The data-format parsers live in `nub-data-formats` so this addon and
/// `nub compile` share ONE implementation. The compiler inlines a data import
/// into the bundle at build time; if it parsed with its own copy, a document
/// could mean one thing run and another compiled. Each returns the JavaScript
/// expression the module's default export is, not a value: a NaN, a `-0`, a
/// `BigInt`, a `Date` and an own `__proto__` key all survive as source text,
/// and the preload emits it verbatim.
#[napi(catch_unwind)]
pub fn yaml_to_js(source: String) -> napi::Result<String> {
    data_to_js(nub_data_formats::parse_yaml(&source))
}

#[napi(catch_unwind)]
pub fn toml_to_js(source: String) -> napi::Result<String> {
    data_to_js(nub_data_formats::parse_toml(&source))
}

#[napi(catch_unwind)]
pub fn json5_to_js(source: String) -> napi::Result<String> {
    data_to_js(nub_data_formats::parse_json5(&source))
}

#[napi(catch_unwind)]
pub fn jsonc_to_js(source: String) -> napi::Result<String> {
    data_to_js(nub_data_formats::parse_jsonc(&source))
}

fn data_to_js(parsed: Result<nub_data_formats::Value, String>) -> napi::Result<String> {
    parsed
        .map(|value| value.to_default_export())
        .map_err(napi::Error::from_reason)
}
