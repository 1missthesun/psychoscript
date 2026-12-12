//! Reading what a program passed to a host function, and the errors the JavaScript half turns into web errors.

use psychoscript::{HostError, HostString, HostValue};

/// An error for the program. The JavaScript half makes "kind" the error's class: a TypeError, or a DOMException
/// with that name.
pub(crate) fn thrown(kind: &str, message: impl Into<String>) -> HostValue {
    HostValue::Error(Box::new(
        HostError::new(message.into()).with_field("kind", HostValue::from(kind)),
    ))
}

pub(crate) fn type_error(message: impl Into<String>) -> HostValue {
    thrown("TypeError", message)
}

/// An error with a Node-style code, such as ENOENT.
pub(crate) fn io_error(error: &std::io::Error, what: &str) -> HostValue {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::AlreadyExists => "EEXIST",
        std::io::ErrorKind::IsADirectory => "EISDIR",
        std::io::ErrorKind::NotADirectory => "ENOTDIR",
        std::io::ErrorKind::DirectoryNotEmpty => "ENOTEMPTY",
        std::io::ErrorKind::TimedOut => "ETIMEDOUT",
        _ => "EIO",
    };
    HostValue::Error(Box::new(
        HostError::new(format!("{what}: {error}"))
            .with_field("kind", HostValue::from("Error"))
            .with_field("code", HostValue::from(code)),
    ))
}

/// Whether a value is labeled (psychoscript's `labels`). The library reads none of what a labeled value holds: an
/// option of one would read as not there.
pub(crate) fn labeled(value: &HostValue) -> bool {
    !std::ptr::eq(value.unlabeled(), value)
}

pub(crate) fn field<'a>(value: Option<&'a HostValue>, key: &str) -> Option<&'a HostValue> {
    match value?.get(key)? {
        HostValue::Undefined | HostValue::Null => None,
        found => Some(found),
    }
}

pub(crate) fn text(value: Option<&HostValue>) -> Option<String> {
    match value? {
        HostValue::String(text) => Some(text.to_string_lossy().into_owned()),
        _ => None,
    }
}

pub(crate) fn number(value: Option<&HostValue>) -> Option<f64> {
    value?.as_f64().filter(|number| number.is_finite())
}

pub(crate) fn flag(value: Option<&HostValue>) -> bool {
    matches!(value, Some(HostValue::Bool(true)))
}

/// An option that is true, false or not there (undefined or null). Anything else is an error and not false, so an
/// option that asks for a secret to be kept never reads as not asking.
pub(crate) fn choice(value: Option<&HostValue>, what: &str) -> Result<Option<bool>, HostValue> {
    match value {
        None => Ok(None),
        Some(HostValue::Bool(set)) => Ok(Some(*set)),
        Some(_) => Err(type_error(format!("{what} is true or false"))),
    }
}

/// The bytes of a string (as UTF-8), a Uint8Array, a Buffer or any other view.
pub(crate) fn bytes(value: Option<&HostValue>) -> Option<Vec<u8>> {
    match value? {
        HostValue::String(text) => Some(text.to_string_lossy().into_owned().into_bytes()),
        HostValue::Bytes(bytes) | HostValue::Buffer(bytes) => Some(bytes.clone()),
        HostValue::TypedArray(array) => Some(array.to_vec()),
        _ => None,
    }
}

pub(crate) fn items(value: Option<&HostValue>) -> Vec<&HostValue> {
    match value {
        Some(HostValue::Array(items)) => items.iter().flatten().collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn entries(value: Option<&HostValue>) -> Vec<(String, &HostValue)> {
    match value {
        Some(HostValue::Object(fields)) => fields
            .iter()
            .map(|(key, value)| (key.to_string_lossy().into_owned(), value))
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn object<const N: usize>(fields: [(&str, HostValue); N]) -> HostValue {
    HostValue::Object(
        fields
            .into_iter()
            .map(|(key, value)| (HostString::from(key), value))
            .collect(),
    )
}
