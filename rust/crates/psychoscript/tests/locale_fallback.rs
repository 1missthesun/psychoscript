//! Fallback behavior of `toLocale*String` and `localeCompare` when the `locale` feature is disabled.

#![cfg(all(not(feature = "locale"), feature = "compiler"))]

use psychoscript::{Json, Runtime};
use serde_json::json;

fn run(code: &str) -> Json {
    match Runtime::make().execute(code).result {
        Ok(value) => value.to_json(),
        Err(d) => json!({ "uncaught": d.message_lossy() }),
    }
}

fn caught_name(expr: &str) -> Json {
    run(&format!(
        "try {{ return {expr} }} catch (e) {{ return e.name }}"
    ))
}

#[test]
fn date_to_locale_fallbacks() {
    assert_eq!(
        run("return new Date(0).toLocaleString()"),
        json!("1970-01-01T00:00:00.000Z")
    );
    assert_eq!(
        run("return new Date(0).toLocaleDateString()"),
        json!("1970-01-01")
    );
    assert_eq!(
        run("return new Date(0).toLocaleTimeString()"),
        json!("00:00:00.000Z")
    );
    assert_eq!(
        run("return new Date(NaN).toLocaleString()"),
        json!("Invalid Date")
    );
    assert_eq!(
        run("return new Date(NaN).toLocaleDateString()"),
        json!("Invalid Date")
    );
    assert_eq!(
        run("return new Date(NaN).toLocaleTimeString()"),
        json!("Invalid Date")
    );
    // Negative and far-future extended ISO years split cleanly on 'T'.
    assert_eq!(
        run("return new Date(Date.UTC(-1, 0, 1)).toLocaleDateString()"),
        json!("-000001-01-01")
    );
    assert_eq!(
        run("return new Date(Date.UTC(-1, 0, 1)).toLocaleTimeString()"),
        json!("00:00:00.000Z")
    );
    assert_eq!(
        run("return new Date(8.64e15).toLocaleDateString()"),
        json!("+275760-09-13")
    );
    assert_eq!(
        run("return new Date(8.64e15).toLocaleTimeString()"),
        json!("00:00:00.000Z")
    );
    // `locales` and `options` (including `null`) are ignored without invoking getters.
    assert_eq!(
        run("return new Date(0).toLocaleString(null, null)"),
        json!("1970-01-01T00:00:00.000Z")
    );
    assert_eq!(
        run(r#"
            let touched = false;
            const opts = { get timeZone() { touched = true; return 'UTC'; } };
            const s = new Date(0).toLocaleDateString('en-US', opts);
            return [s, touched];
        "#),
        json!(["1970-01-01", false])
    );
}

#[test]
fn number_bigint_and_array_to_locale_fallbacks() {
    assert_eq!(
        run("return (1234.5).toLocaleString('en-US')"),
        json!("1234.5")
    );
    assert_eq!(run("return (-0).toLocaleString()"), json!("0"));
    assert_eq!(run("return NaN.toLocaleString()"), json!("NaN"));
    assert_eq!(run("return Infinity.toLocaleString()"), json!("Infinity"));
    assert_eq!(
        run("return (-Infinity).toLocaleString()"),
        json!("-Infinity")
    );
    assert_eq!(
        run("return (1234567n).toLocaleString('en-US')"),
        json!("1234567")
    );
    assert_eq!(
        run("return (-1234567n).toLocaleString(null, null)"),
        json!("-1234567")
    );
    assert_eq!(
        run("return [1000, 2000].toLocaleString('en-US')"),
        json!("1000,2000")
    );
    assert_eq!(run("return (42).toLocaleString(null, null)"), json!("42"));
}

#[test]
fn string_locale_compare_fallback_uses_nfc_and_utf16_order() {
    assert_eq!(run("return 'a'.localeCompare('b')"), json!(-1));
    assert_eq!(run("return 'a'.localeCompare('a')"), json!(0));
    assert_eq!(run("return 'b'.localeCompare('a')"), json!(1));
    // Pure ASCII and UTF-16 code-unit ordering.
    assert_eq!(run("return 'B'.localeCompare('a')"), json!(-1));
    assert_eq!(run("return 'ä'.localeCompare('z')"), json!(1));
    // ECMA-262 canonical equivalence via NFC normalization.
    assert_eq!(run(r#"return '\u00e9'.localeCompare('e\u0301')"#), json!(0));
    assert_eq!(
        run(r#"return '\uD800\u00e9'.localeCompare('\uD800e\u0301')"#),
        json!(0)
    );
    assert_eq!(run(r#"return '\uD800'.localeCompare('\uDC00')"#), json!(-1));
    // Omitted `that` coerces to "undefined".
    assert_eq!(run("return 'undefined'.localeCompare()"), json!(0));
    assert_eq!(run("return 'a'.localeCompare()"), json!(-1));
    // `locales` and `options` (including `null`) are ignored.
    assert_eq!(run("return 'a'.localeCompare('b', null, null)"), json!(-1));
}

#[test]
fn invalid_receivers_still_throw_type_error() {
    assert_eq!(
        caught_name("Date.prototype.toLocaleString.call({})"),
        json!("TypeError")
    );
    assert_eq!(
        caught_name("Date.prototype.toLocaleDateString.call(0)"),
        json!("TypeError")
    );
    assert_eq!(
        caught_name("Date.prototype.toLocaleTimeString.call(null)"),
        json!("TypeError")
    );
    assert_eq!(
        caught_name("Number.prototype.toLocaleString.call('1')"),
        json!("TypeError")
    );
    assert_eq!(
        caught_name("BigInt.prototype.toLocaleString.call(1)"),
        json!("TypeError")
    );
    assert_eq!(
        caught_name("String.prototype.localeCompare.call(null, 'a')"),
        json!("TypeError")
    );
    assert_eq!(
        caught_name("String.prototype.localeCompare.call(undefined, 'a')"),
        json!("TypeError")
    );
}
