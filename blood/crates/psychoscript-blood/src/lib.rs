//! A Rust embedder for the PsychoScript runtime the Blood side of this repository builds:
//! `blood/bin/libpsychoscript_blood.dylib`, through the C11 ABI in
//! `blood/psychoscript/src/abi.blood` (see `blood/ARCHITECTURE.md`, Wave 4).
//!
//! Nothing here depends on the `psychoscript` crate: every program this crate runs, every value it
//! hands a host function and every snapshot it saves crosses the `ps_*` C ABI, and nothing else.
//!
//! ```no_run
//! use psychoscript_blood::{HostFunction, HostValue, Runtime, reference_tools_namespace};
//!
//! let double = HostFunction::new(|args, _| {
//!     Ok(HostValue::from(args.first().and_then(HostValue::as_f64).unwrap_or(0.0) * 2.0))
//! });
//! let runtime = Runtime::new()
//!     .host_fn("double", double)
//!     .namespace("tools", reference_tools_namespace());
//! let outcome = runtime.execute("return double(21)");
//! assert_eq!(outcome.result.unwrap(), 42.0);
//! ```
//!
//! Host work is a `Future` for an async host function and a closure for a synchronous one. A
//! synchronous host function borrows a typed-array argument's bytes for the call (a [`TypedArray`]),
//! with no copy; an async or durable one gets the program's values as copies. A durable host function
//! suspends the run (`execute_resumable`) until the host answers it with [`Runtime::resume_call`],
//! and a suspended run can be saved with [`Runtime::to_bytes`] and picked up in another process of
//! the same build with [`Runtime::from_bytes`].

pub mod ffi;

/// The JSON crate an outcome's values are: `serde_json::Value`, with object keys in the order the
/// program wrote them.
pub use serde_json::{self, Map, Value as Json};

use std::borrow::Cow;
use std::cell::RefCell;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The ABI version the linked `libpsychoscript_blood` implements.
pub fn abi_version() -> u32 {
    unsafe { ffi::ps_abi_version() }
}

/// Returns the calling thread's last `--cdylib` trap diagnostic, if any.
pub fn last_trap_error() -> Option<String> {
    let mut buf = vec![0u8; 1024];
    let n = unsafe { ffi::ps_last_trap_error(buf.as_mut_ptr(), buf.len()) };
    if n <= 0 {
        return None;
    }
    let take = (n as usize).min(buf.len());
    Some(String::from_utf8_lossy(&buf[..take]).into_owned())
}

/// Triggers the `--cdylib` trap-isolation self-test (`0` succeeds, `1` triggers a caught Blood
/// bounds-check trap and returns `Err(trap_diagnostic)` without killing the host process).
pub fn trap_self_test(kind: u32) -> Result<(), String> {
    let rc = unsafe { ffi::ps_runtime_trap_self_test(kind) };
    if rc == 0 {
        Ok(())
    } else if rc == ffi::PS_ERR_TRAP {
        Err(last_trap_error().unwrap_or_else(|| "caught Blood trap".to_owned()))
    } else {
        Err(abi_message(rc))
    }
}

// ---------------------------------------------------------------------------
// Outcomes and diagnostics
// ---------------------------------------------------------------------------

/// What one object counts toward [`Limits::max_heap_bytes`] in the size model.
pub const OBJECT_BYTES: u64 = 64;

/// What one string counts toward [`Limits::max_heap_bytes`] in the size model.
pub const STRING_BYTES: u64 = 16;

/// What the embedder calls the settings behind [`Limits`]: a limit stop's message names the setting
/// that raises it. Never saved in snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimitNames {
    pub max_objects: Option<&'static str>,
    pub max_strings: Option<&'static str>,
    pub max_heap_bytes: Option<&'static str>,
    pub max_result_bytes: Option<&'static str>,
}

/// What a run may spend, as [`Runtime::limits`] takes it. `None` leaves a limit unset (the
/// runtime's default), as the reference's `Limits` does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// The longest the run may take, in milliseconds.
    pub timeout_ms: Option<u64>,
    /// The most bytes of logs and value JSON the outcome may carry.
    pub max_output_bytes: Option<usize>,
    /// The most bytes of JSON the run's result may be, on its own.
    pub max_result_bytes: Option<usize>,
    /// The most bytes the run's reachable heap may hold.
    pub max_heap_bytes: Option<u64>,
    /// The most live objects the run may hold.
    pub max_objects: Option<usize>,
    /// The most live strings the run may hold.
    pub max_strings: Option<usize>,
    /// The most elements an array may hold.
    pub max_array_length: Option<usize>,
    /// The deepest nesting a value may have where it crosses between the program and the host.
    pub max_value_depth: Option<usize>,
    /// The most bytes of source code a compile or an execute accepts (256 KiB by default).
    pub max_source_bytes: Option<usize>,
    /// The longest stretch of compute between awaits the host may run.
    pub slice_ms: Option<u64>,
    /// The most steps (loop back-edges, calls and jobs) the run may take.
    pub max_steps: Option<u64>,
    /// Host-facing setting names for limit stop remedies.
    pub names: LimitNames,
}

/// How a host call translates program functions that cross it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TranslateFunctions {
    /// A function crossing to the host fails the call (`InvalidDataValue`).
    #[default]
    Error,
    /// The property holding it is left out.
    Drop,
    /// It crosses as the text `"<function>"`.
    Mark,
    /// It crosses as its source text.
    Source,
}

impl TranslateFunctions {
    fn code(self) -> u32 {
        match self {
            TranslateFunctions::Error => 0,
            TranslateFunctions::Drop => 1,
            TranslateFunctions::Mark => 2,
            TranslateFunctions::Source => 3,
        }
    }
}

/// How a host call treats a promise in its arguments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TranslatePromises {
    /// An un-awaited promise fails the call.
    #[default]
    Error,
    /// The arguments await their promises first.
    Await,
}

impl TranslatePromises {
    fn code(self) -> u32 {
        match self {
            TranslatePromises::Error => 0,
            TranslatePromises::Await => 1,
        }
    }
}

/// The translation rules of host calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Translate {
    /// What a function in an argument or a return value becomes.
    pub functions: TranslateFunctions,
    /// Whether an argument's promise is awaited.
    pub promises: TranslatePromises,
}

/// A failure: the reference's `Diagnostic`, with the kind's name, the message (which for a thrown
/// error carries its stack) and where it happened when the runtime knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// The kind's name: `"ParseError"`, `"StepExceeded"`, a host failure's kind (`"NotFound"`), and
    /// so on.
    pub kind: String,
    /// The message, or an error's stack.
    pub message: String,
    /// The 1-based line and column where it happened, when the runtime located it.
    pub location: Option<(u32, u32)>,
}

impl Diagnostic {
    /// A diagnostic with a kind's name and a message, not located.
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            location: None,
        }
    }

    /// The diagnostic an outcome envelope's error fields name.
    fn from_json(value: &Json) -> Self {
        let fields = value
            .get("error")
            .and_then(Json::as_object)
            .or_else(|| value.as_object());
        let fields = match fields {
            Some(fields) => fields,
            None => return Diagnostic::new("ExecutionFailure", value.to_string()),
        };
        Self::located(
            fields
                .get("kind")
                .and_then(Json::as_str)
                .unwrap_or("ExecutionFailure")
                .to_owned(),
            fields
                .get("message")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            fields.get("line").and_then(Json::as_u64).unwrap_or(0),
            fields.get("col").and_then(Json::as_u64).unwrap_or(0),
        )
    }

    /// A diagnostic a kind, a message and the 1-based line and column it happened at name; a line or
    /// a column below 1 leaves it unlocated.
    fn located(kind: String, message: String, line: u64, col: u64) -> Self {
        let location = if line >= 1 && col >= 1 {
            Some((line as u32, col as u32))
        } else {
            None
        };
        Self {
            kind,
            message,
            location,
        }
    }
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)?;
        if let Some((line, col)) = self.location {
            write!(f, " (line {line}, column {col})")?;
        }
        Ok(())
    }
}

impl std::error::Error for Diagnostic {}

/// A host call a suspended run waits for: its id, its path and the arguments it was called with.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingCall {
    /// The id to answer with [`Runtime::resume_call`].
    pub call_id: u64,
    /// The host function's name, or a namespace call's dotted path.
    pub path: String,
    /// The call's arguments as JSON.
    pub args: Json,
}

/// What a run produced: its value or failure, the logs and warnings it made, and whether it
/// suspended on a durable host call.
#[derive(Clone, Debug)]
pub struct Outcome {
    /// The program's value, or what ended it.
    pub result: Result<Json, Diagnostic>,
    /// What the program logged, in order.
    pub logs: Vec<String>,
    /// Warnings the run collected.
    pub warnings: Vec<Diagnostic>,
    /// Whether `max_output_bytes` cut logs or warnings.
    pub truncated: bool,
    /// The metadata the program set, or `null`.
    pub metadata: Json,
    /// Whether the run stopped on a durable host call (see [`Outcome::pending`]).
    pub suspended: bool,
    /// The host call the run waits for while suspended.
    pub pending: Option<PendingCall>,
}

impl Outcome {
    /// The program's value, when it succeeded.
    pub fn value(&self) -> Option<&Json> {
        self.result.as_ref().ok()
    }

    /// The failure that ended the run, when it failed.
    pub fn error(&self) -> Option<&Diagnostic> {
        self.result.as_ref().err()
    }

    /// An outcome with no logs, warnings or metadata that failed with `kind` and `message`.
    fn failure(kind: &str, message: impl Into<String>) -> Self {
        Self {
            result: Err(Diagnostic::new(kind, message)),
            logs: Vec::new(),
            warnings: Vec::new(),
            truncated: false,
            metadata: Json::Null,
            suspended: false,
            pending: None,
        }
    }
}

/// A resumable execution: [`Runtime::run`]'s handle on an outcome, with the suspended run still
/// inside the runtime ready to be resumed or saved.
#[derive(Clone, Debug)]
pub struct Run {
    outcome: Outcome,
}

impl Run {
    /// The outcome the run stopped at (a value, a failure, or a suspension).
    pub fn outcome(&self) -> &Outcome {
        &self.outcome
    }

    /// Takes the outcome.
    pub fn into_outcome(self) -> Outcome {
        self.outcome
    }

    /// Whether the run suspended on a durable host call.
    pub fn suspended(&self) -> bool {
        self.outcome.suspended
    }

    /// The call the run waits for, while suspended.
    pub fn pending(&self) -> Option<&PendingCall> {
        self.outcome.pending.as_ref()
    }
}

// ---------------------------------------------------------------------------
// Values crossing the ABI
// ---------------------------------------------------------------------------

/// A typed array the program lent to a synchronous host call: its element kind (an `ffi::ELEM_*`
/// value) and its bytes, read in place and valid only for the duration of the call. Elements are
/// little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypedArray<'a> {
    /// The element kind: `ffi::ELEM_F32` for a `Float32Array`, and so on.
    pub elem_kind: u32,
    /// The view's bytes, without a copy.
    pub bytes: &'a [u8],
}

impl<'a> TypedArray<'a> {
    /// A view of `bytes` as elements of `elem_kind`.
    pub fn new(elem_kind: u32, bytes: &'a [u8]) -> Self {
        Self { elem_kind, bytes }
    }

    /// The element kind's name (`"Float32Array"`, `"Uint8Array"`, `"ArrayBuffer"`, ...).
    pub fn kind_name(&self) -> &'static str {
        elem_name(self.elem_kind)
    }

    /// The number of bytes in the view.
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// The number of elements in the view.
    pub fn len(&self) -> usize {
        let width = elem_width(self.elem_kind);
        self.bytes
            .len()
            .checked_div(width)
            .unwrap_or(self.bytes.len())
    }

    /// Whether the view holds no elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A value a host function takes or gives, as the ABI carries it: JSON data, or a typed array's bytes.
#[derive(Clone, Debug, PartialEq)]
pub enum HostValue {
    /// `null`.
    Null,
    /// A boolean.
    Bool(bool),
    /// A number.
    Number(f64),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<HostValue>),
    /// An object, its fields in the program's order.
    Object(Vec<(String, HostValue)>),
    /// A typed array's bytes, little-endian: `elem_kind` is an `ffi::ELEM_*` value.
    TypedBytes {
        /// The element kind.
        elem_kind: u32,
        /// The view's bytes.
        bytes: Vec<u8>,
    },
}

impl HostValue {
    /// An object from its fields, in order.
    pub fn object<K: Into<String>>(fields: impl IntoIterator<Item = (K, HostValue)>) -> Self {
        HostValue::Object(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// An array from its items.
    pub fn array(items: impl IntoIterator<Item = HostValue>) -> Self {
        HostValue::Array(items.into_iter().collect())
    }

    /// The value as a number, when it is one.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            HostValue::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// The value as a string, when it is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            HostValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// The value as data. A typed array crosses as its numeric-keyed object form, as the program's
    /// own `JSON.stringify` writes it; a non-finite number crosses as `null`.
    pub fn to_json(&self) -> Json {
        match self {
            HostValue::Null => Json::Null,
            HostValue::Bool(b) => Json::Bool(*b),
            HostValue::Number(n) => match serde_json::Number::from_f64(*n) {
                Some(n) => Json::Number(n),
                None => Json::Null,
            },
            HostValue::String(s) => Json::String(s.clone()),
            HostValue::Array(items) => Json::Array(items.iter().map(HostValue::to_json).collect()),
            HostValue::Object(fields) => {
                let mut map = Map::new();
                for (key, value) in fields {
                    map.insert(key.clone(), value.to_json());
                }
                Json::Object(map)
            }
            HostValue::TypedBytes { elem_kind, bytes } => typed_json(*elem_kind, bytes),
        }
    }

    /// The value a JSON value names, recognizing the typed-array marker the runtime uses for a copy.
    pub fn from_json(value: &Json) -> Self {
        match value {
            Json::Null => HostValue::Null,
            Json::Bool(b) => HostValue::Bool(*b),
            Json::Number(n) => HostValue::Number(n.as_f64().unwrap_or(f64::NAN)),
            Json::String(s) => HostValue::String(s.clone()),
            Json::Array(items) => {
                HostValue::Array(items.iter().map(HostValue::from_json).collect())
            }
            Json::Object(map) => match typed_marker(map) {
                Some((elem_kind, bytes)) => HostValue::TypedBytes { elem_kind, bytes },
                None => HostValue::Object(
                    map.iter()
                        .map(|(k, v)| (k.clone(), HostValue::from_json(v)))
                        .collect(),
                ),
            },
        }
    }
}

/// Reads a host value straight from its JSON, with no intermediate `serde_json::Value` tree: an
/// argument array Blood passes is one visit per byte it holds, and every string is built once.
impl<'de> Deserialize<'de> for HostValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HostValueVisitor;

        impl<'de> Visitor<'de> for HostValueVisitor {
            type Value = HostValue;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a PsychoScript value")
            }

            fn visit_unit<E>(self) -> Result<HostValue, E> {
                Ok(HostValue::Null)
            }

            fn visit_none<E>(self) -> Result<HostValue, E> {
                Ok(HostValue::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<HostValue, D::Error>
            where
                D: Deserializer<'de>,
            {
                HostValue::deserialize(deserializer)
            }

            fn visit_bool<E>(self, value: bool) -> Result<HostValue, E> {
                Ok(HostValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<HostValue, E> {
                Ok(HostValue::Number(value as f64))
            }

            fn visit_u64<E>(self, value: u64) -> Result<HostValue, E> {
                Ok(HostValue::Number(value as f64))
            }

            fn visit_f64<E>(self, value: f64) -> Result<HostValue, E> {
                Ok(HostValue::Number(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<HostValue, E> {
                Ok(HostValue::String(value.to_owned()))
            }

            fn visit_string<E>(self, value: String) -> Result<HostValue, E> {
                Ok(HostValue::String(value))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<HostValue, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(64));
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(HostValue::Array(items))
            }

            fn visit_map<A>(self, mut map: A) -> Result<HostValue, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = Vec::with_capacity(map.size_hint().unwrap_or(0).min(64));
                while let Some((key, value)) = map.next_entry::<String, HostValue>()? {
                    fields.push((key, value));
                }
                Ok(typed_or_object(fields))
            }
        }

        deserializer.deserialize_any(HostValueVisitor)
    }
}

/// Writes a host value as the JSON its `to_json` names, without building a `serde_json::Value` tree
/// first, so one answer crosses straight into the buffer Blood owns.
impl Serialize for HostValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            HostValue::Null => serializer.serialize_unit(),
            HostValue::Bool(value) => serializer.serialize_bool(*value),
            HostValue::Number(number) => JsonNumber(*number).serialize(serializer),
            HostValue::String(text) => serializer.serialize_str(text),
            HostValue::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            HostValue::Object(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
            HostValue::TypedBytes { elem_kind, bytes } => {
                struct WireTyped<'a>(u32, &'a [u8]);
                impl Serialize for WireTyped<'_> {
                    fn serialize<S>(&self, s: S) -> Result<S::Ok, S::Error>
                    where
                        S: Serializer,
                    {
                        let mut pair = s.serialize_seq(Some(2))?;
                        pair.serialize_element(&self.0)?;
                        pair.serialize_element(self.1)?;
                        pair.end()
                    }
                }
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("__ps_typed", &WireTyped(*elem_kind, bytes))?;
                map.end()
            }
        }
    }
}



/// A number as the JSON writes it: a non-finite one is `null`, as the program's own
/// `JSON.stringify` writes it.
struct JsonNumber(f64);

impl Serialize for JsonNumber {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.0.is_finite() {
            serializer.serialize_f64(self.0)
        } else {
            serializer.serialize_unit()
        }
    }
}

/// The value an object's fields name: the typed-array marker when they are exactly that, else the
/// object itself.
fn typed_or_object(fields: Vec<(String, HostValue)>) -> HostValue {
    if fields.len() == 1 {
        let (key, value) = &fields[0];
        if key == "__ps_typed"
            && let HostValue::Array(pair) = value
            && pair.len() == 2
            && let Some(elem_kind) = elem_kind_of_value(&pair[0])
            && let HostValue::Array(raw) = &pair[1]
        {
            let mut bytes = Vec::with_capacity(raw.len());
            for item in raw {
                if let HostValue::Number(n) = item {
                    bytes.push((*n as u64 & 0xff) as u8);
                }
            }
            return HostValue::TypedBytes { elem_kind, bytes };
        }
        if (key == "$typed" || key == "typed")
            && let Some((elem_kind, bytes)) = typed_marker_value(value)
        {
            return HostValue::TypedBytes { elem_kind, bytes };
        }
    }
    HostValue::Object(fields)
}

/// The typed-array marker's elements (`[<kind>, [<values>]]`), from a value rather than a map.
fn typed_marker_value(value: &HostValue) -> Option<(u32, Vec<u8>)> {
    let HostValue::Array(pair) = value else {
        return None;
    };
    if pair.len() != 2 {
        return None;
    }
    let kind = elem_kind_of_value(&pair[0])?;
    let HostValue::Array(values) = &pair[1] else {
        return None;
    };
    let mut bytes = Vec::with_capacity(values.len() * elem_width(kind));
    for value in values {
        let HostValue::Number(number) = value else {
            return None;
        };
        push_elem(&mut bytes, kind, *number);
    }
    Some((kind, bytes))
}

/// The element kind a value names, as `elem_kind_of` reads it from JSON.
fn elem_kind_of_value(value: &HostValue) -> Option<u32> {
    match value {
        HostValue::Number(number) => {
            let number = *number;
            if !number.is_finite() || number < 0.0 || number.fract() != 0.0 {
                return None;
            }
            u32::try_from(number as u64)
                .ok()
                .filter(|kind| *kind <= ffi::ELEM_BIG_U64)
        }
        HostValue::String(name) => elem_kind_of_name(name),
        _ => None,
    }
}

impl From<()> for HostValue {
    fn from(_: ()) -> Self {
        HostValue::Null
    }
}

impl From<bool> for HostValue {
    fn from(value: bool) -> Self {
        HostValue::Bool(value)
    }
}

impl From<f64> for HostValue {
    fn from(value: f64) -> Self {
        HostValue::Number(value)
    }
}

impl From<f32> for HostValue {
    fn from(value: f32) -> Self {
        HostValue::Number(value as f64)
    }
}

impl From<i64> for HostValue {
    fn from(value: i64) -> Self {
        HostValue::Number(value as f64)
    }
}

impl From<i32> for HostValue {
    fn from(value: i32) -> Self {
        HostValue::Number(value as f64)
    }
}

impl From<u64> for HostValue {
    fn from(value: u64) -> Self {
        HostValue::Number(value as f64)
    }
}

impl From<u32> for HostValue {
    fn from(value: u32) -> Self {
        HostValue::Number(value as f64)
    }
}

impl From<&str> for HostValue {
    fn from(value: &str) -> Self {
        HostValue::String(value.to_owned())
    }
}

impl From<String> for HostValue {
    fn from(value: String) -> Self {
        HostValue::String(value)
    }
}

impl From<Vec<HostValue>> for HostValue {
    fn from(value: Vec<HostValue>) -> Self {
        HostValue::Array(value)
    }
}

impl From<Json> for HostValue {
    fn from(value: Json) -> Self {
        HostValue::from_json(&value)
    }
}

/// A failure a host function raises: the kind's name (a host failure's, such as `"NotFound"`, or
/// `"TypeError"`) and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError {
    /// The kind the failure names.
    pub kind: String,
    /// Its message.
    pub message: String,
}

impl HostError {
    /// A failure of `kind` with `message`.
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }

    /// The host failure `HostFailure`.
    pub fn host(message: impl Into<String>) -> Self {
        Self::new("HostFailure", message)
    }

    /// The host failure `NotFound`.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("NotFound", message)
    }

    /// A `TypeError`.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::new("TypeError", message)
    }

    /// A `RangeError`.
    pub fn range(message: impl Into<String>) -> Self {
        Self::new("RangeError", message)
    }

    /// An `Error`.
    pub fn generic(message: impl Into<String>) -> Self {
        Self::new("Error", message)
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for HostError {}

/// A future a host function returns: its answer, or what it failed with.
pub type HostFuture = Pin<Box<dyn Future<Output = Result<HostValue, HostError>> + Send + 'static>>;

/// A synchronous host function body.
pub type SyncHostFn = Box<
    dyn for<'a> Fn(Vec<HostValue>, Option<TypedArray<'a>>) -> Result<HostValue, HostError>
        + Send
        + Sync,
>;
/// An asynchronous host function body.
pub type AsyncHostFn = Arc<dyn Fn(Vec<HostValue>) -> HostFuture + Send + Sync>;

/// A host function: one body, synchronous or asynchronous, and whether calling it suspends the run.
///
/// A synchronous body gets a typed array's bytes borrowed for the call; an asynchronous one gets
/// copies and runs on the calling thread when the program calls it.
pub struct HostFunction {
    /// The synchronous body, when there is one.
    pub sync: Option<SyncHostFn>,
    /// The asynchronous body, when there is one.
    pub async_fn: Option<AsyncHostFn>,
    /// Whether the call suspends the run for [`Runtime::resume_call`] to answer.
    pub durable: bool,
    /// The `length` the function reports.
    pub length: u32,
}

impl HostFunction {
    /// A synchronous host function.
    pub fn new<F>(f: F) -> Self
    where
        F: for<'a> Fn(Vec<HostValue>, Option<TypedArray<'a>>) -> Result<HostValue, HostError>
            + Send
            + Sync
            + 'static,
    {
        Self {
            sync: Some(Box::new(f)),
            async_fn: None,
            durable: false,
            length: 0,
        }
    }

    /// An asynchronous host function.
    pub fn new_async<F, Fut>(f: F) -> Self
    where
        F: Fn(Vec<HostValue>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<HostValue, HostError>> + Send + 'static,
    {
        let f = Arc::new(f);
        Self {
            sync: None,
            async_fn: Some(Arc::new(move |args| -> HostFuture { Box::pin(f(args)) })),
            durable: false,
            length: 0,
        }
    }

    /// Marks the function durable: calling it suspends a resumable run, and the host answers the
    /// pending call with [`Runtime::resume_call`]. A durable function's body is not run.
    pub fn durable(mut self) -> Self {
        self.durable = true;
        self
    }

    /// Sets the `length` the function reports.
    pub fn length(mut self, length: u32) -> Self {
        self.length = length;
        self
    }
}

/// A namespace's key function: the names under a dotted path.
pub type NamespaceKeys = Box<dyn Fn(&str) -> Result<Vec<String>, HostError> + Send + Sync>;
/// A namespace's call function: the call at a dotted path.
pub type NamespaceCall = Box<
    dyn for<'a> Fn(&str, Vec<HostValue>, Option<TypedArray<'a>>) -> Result<HostValue, HostError>
        + Send
        + Sync,
>;

/// A borrowed host value pointing straight into the callback's JSON argument buffer, with zero heap
/// allocation per call for primitives, unescaped ASCII strings, and flat objects of them.
#[derive(Clone, Copy, Debug)]
enum BorrowedValue<'a> {
    Null,
    Bool(bool),
    Number(f64),
    Str(&'a str),
    /// Slice range `start..end` inside the thread-local borrowed field scratch buffer.
    Object(usize, usize),
}

type BorrowedNamespaceCall = Box<
    dyn for<'a> Fn(
            &str,
            &[BorrowedValue<'a>],
            &[(&'a str, BorrowedValue<'a>)],
            Option<TypedArray<'a>>,
        ) -> Option<Result<BorrowedValue<'a>, HostError>>
        + Send
        + Sync,
>;

/// A lazy host namespace, such as the conformance `tools`: `keys` names the members under a dotted
/// path, and `call` runs the function at a dotted path.
///
/// A path is relative to the namespace: `""` is the namespace itself, `"git"` its `git` member and
/// `"git.status"` the `status` under it.
pub struct Namespace {
    /// The names under a path; an empty list for a function's path.
    pub keys: NamespaceKeys,
    /// The call at a path. A synchronous call lends a typed array's bytes, like [`HostFunction::new`].
    pub call: NamespaceCall,
    /// Optional zero-allocation borrowed fast path; returning `None` falls back to `call`.
    call_borrowed: Option<BorrowedNamespaceCall>,
    /// Whether every synchronous call reads a lent typed array only through [`TypedArray`] and never
    /// through its arguments. When set, a call skips copying the borrowed bytes into `args[0]`; a
    /// general callback leaves it false and still sees the typed array as a [`HostValue::TypedBytes`]
    /// copy.
    skip_lend_copy: bool,
}

impl Namespace {
    /// A namespace from its key and call closures.
    pub fn new<K, C>(keys: K, call: C) -> Self
    where
        K: Fn(&str) -> Result<Vec<String>, HostError> + Send + Sync + 'static,
        C: for<'a> Fn(&str, Vec<HostValue>, Option<TypedArray<'a>>) -> Result<HostValue, HostError>
            + Send
            + Sync
            + 'static,
    {
        Self {
            keys: Box::new(keys),
            call: Box::new(call),
            call_borrowed: None,
            skip_lend_copy: false,
        }
    }

    /// Attaches a zero-allocation borrowed fast path for calls whose arguments are simple JSON
    /// primitives, unescaped ASCII strings, or flat objects of them.
    fn with_borrowed<B>(mut self, borrowed: B) -> Self
    where
        B: for<'a> Fn(
                &str,
                &[BorrowedValue<'a>],
                &[(&'a str, BorrowedValue<'a>)],
                Option<TypedArray<'a>>,
            ) -> Option<Result<BorrowedValue<'a>, HostError>>
            + Send
            + Sync
            + 'static,
    {
        self.call_borrowed = Some(Box::new(borrowed));
        self
    }

    /// Marks the namespace as reading a lent typed array only through [`TypedArray`]: a synchronous
    /// call then skips copying the bytes into `args[0]`.
    fn lend_only(mut self) -> Self {
        self.skip_lend_copy = true;
        self
    }
}

// ---------------------------------------------------------------------------
// The runtime
// ---------------------------------------------------------------------------

/// The output buffer a call starts with; a larger outcome asks for the real size and reads the last
/// outcome again rather than running anything twice.
const OUT_BUF_INITIAL: usize = 64 * 1024;
/// The size a handle's scratch outcome buffer starts at. It is small on purpose: a 64 KiB buffer is
/// a large-zone allocation on macOS (a fresh `madvise` per run), and most outcomes fit in a page,
/// so the buffer grows only when an outcome asks for more.
const OUT_BUF_SCRATCH: usize = 4 * 1024;
/// How many times a buffer too small is grown before the call gives up.
const GROW_ATTEMPTS: usize = 4;

/// The largest answer a callback caches for Blood's retry. Blood never retries past 16 MiB (and
/// refuses an answer above the run's heap budget first), so a larger answer would never be read back.
const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// FNV-1a's 64-bit offset basis and prime, for the `keys` answers a path names.
const FNV_OFFSET: u64 = 0x0000_cbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// What a callback's oversized answer is cached as, so Blood's retry with a bigger buffer reads the
/// answer instead of running the host body a second time: the call it answered, and its JSON bytes.
struct AnswerCache {
    /// The call an oversized answer was given for, and the answer's JSON bytes.
    slot: Mutex<Option<(u64, Vec<u8>)>>,
    /// Whether `slot` may hold an answer. A callback's calls almost always find the cache empty, and
    /// this flag lets them skip the mutex entirely on that path.
    non_empty: AtomicBool,
}

impl AnswerCache {
    /// An empty cache.
    const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            non_empty: AtomicBool::new(false),
        }
    }
}

struct HostBinding {
    function: HostFunction,
    /// The answer a call asked more room for, waiting for Blood to repeat the same `call_id`.
    cache: AnswerCache,
    /// The run's `timeout_ms` budget in milliseconds, `0` for none. Shared with `Handle` so a limit
    /// installed after the function was registered still bounds the async call it drives.
    timeout_ms: Arc<AtomicU64>,
}

struct NamespaceBinding {
    name: String,
    namespace: Namespace,
    /// The last oversized answer (a `keys` list or a `call` value), served to Blood's retry.
    cache: AnswerCache,
}

/// One handle to a `PsRuntime`, and the boxed Rust callbacks its registrations point at. The
/// callbacks' boxes must outlive the runtime, and are dropped after it is freed.
/// Decision returned by a control-flow label hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LabelVerdict {
    /// Proceed using the value's own truthiness/nullishness.
    Allow,
    /// Override a Branch/Logical/Nullish decision with `bool` (ignored on other kinds).
    Take(bool),
    /// Throw a catchable, located error at the decision site.
    Err { kind: String, message: String },
    /// Halt execution immediately, skipping all `catch` and `finally` blocks.
    Abort { kind: String, message: String },
}

/// Answer returned by a label derivation hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DerivedVerdict {
    /// Keep derived labels (recording 1-step origin or text parts).
    Allow,
    /// Replace the operation's result with a JSON value (plain to declassify, or `__ps_labeled`).
    Give(String),
    /// Throw a catchable error at the operation site.
    Err { kind: String, message: String },
    /// Halt execution uncatchably at the operation site.
    Abort { kind: String, message: String },
}

/// Configuration for enabling `psychoscript-std` (`env`, `fs`, `process`, `crypto`, `sealedBox`, `fetch`, `time`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct StdOptions {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    pub fs_restricted: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fs_roots: Vec<String>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    pub inherit_env: bool,
    pub http_restricted: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub http_allowed_hosts: Vec<String>,
    pub http_deny_private_ips: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
}

type DecideHookBox = Box<dyn Fn(&str) -> LabelVerdict>;
type DeriveHookBox = Box<dyn Fn(&str) -> DerivedVerdict>;

struct LabelHookBinding {
    cb: DecideHookBox,
}

struct DeriveHookBinding {
    cb: DeriveHookBox,
}

unsafe extern "C" fn label_decide_trampoline(
    user_data: u64,
    json_ptr: *const u8,
    json_len: usize,
    out_ptr: *mut u8,
    out_len: usize,
) -> i64 {
    if user_data == 0 {
        return 0;
    }
    let binding = unsafe { &*(user_data as *const LabelHookBinding) };
    let slice = if json_ptr.is_null() || json_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(json_ptr, json_len) }
    };
    let text = String::from_utf8_lossy(slice);
    let verdict =
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (binding.cb)(&text))) {
            Ok(v) => v,
            Err(_) => LabelVerdict::Abort {
                kind: "HostPanic".to_owned(),
                message: "label decide hook panicked".to_owned(),
            },
        };
    match verdict {
        LabelVerdict::Allow => 0,
        LabelVerdict::Take(true) => 1,
        LabelVerdict::Take(false) => 2,
        LabelVerdict::Err { kind, message } => {
            write_hook_failure(&kind, &message, out_ptr, out_len);
            3
        }
        LabelVerdict::Abort { kind, message } => {
            write_hook_failure(&kind, &message, out_ptr, out_len);
            4
        }
    }
}

unsafe extern "C" fn label_derive_trampoline(
    user_data: u64,
    json_ptr: *const u8,
    json_len: usize,
    out_ptr: *mut u8,
    out_len: usize,
) -> i64 {
    if user_data == 0 {
        return 0;
    }
    let binding = unsafe { &*(user_data as *const DeriveHookBinding) };
    let slice = if json_ptr.is_null() || json_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(json_ptr, json_len) }
    };
    let text = String::from_utf8_lossy(slice);
    let verdict =
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (binding.cb)(&text))) {
            Ok(v) => v,
            Err(_) => DerivedVerdict::Abort {
                kind: "HostPanic".to_owned(),
                message: "label derive hook panicked".to_owned(),
            },
        };
    match verdict {
        DerivedVerdict::Allow => 0,
        DerivedVerdict::Give(json) => {
            let bytes = json.as_bytes();
            if !out_ptr.is_null() && bytes.len() <= out_len && !bytes.is_empty() {
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_ptr, bytes.len()) };
                bytes.len() as i64
            } else {
                0
            }
        }
        DerivedVerdict::Err { kind, message } => {
            write_hook_failure(&kind, &message, out_ptr, out_len);
            -1
        }
        DerivedVerdict::Abort { kind, message } => {
            write_hook_failure(&kind, &message, out_ptr, out_len);
            -2
        }
    }
}

fn write_hook_failure(kind: &str, message: &str, out_ptr: *mut u8, out_len: usize) {
    if out_ptr.is_null() || out_len == 0 {
        return;
    }
    let combined = format!(
        "{kind}
{message}"
    );
    let bytes = combined.as_bytes();
    let n = bytes.len().min(out_len - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_ptr, n);
        *out_ptr.add(n) = 0;
    }
}

struct Handle {
    rt: u64,
    // Boxed, so each binding's address (the callback's `user_data`) never moves when a later
    // registration grows the vector.
    #[allow(clippy::vec_box)]
    host_fns: RefCell<Vec<Box<HostBinding>>>,
    #[allow(clippy::vec_box)]
    namespaces: RefCell<Vec<Box<NamespaceBinding>>>,
    #[allow(clippy::vec_box)]
    label_hooks: RefCell<Vec<Box<LabelHookBinding>>>,
    #[allow(clippy::vec_box)]
    derive_hooks: RefCell<Vec<Box<DeriveHookBinding>>>,
    /// The run's `timeout_ms` budget in milliseconds, `0` for none, shared with every binding so an
    /// async host call parks against the same deadline the Blood VM enforces.
    timeout_ms: Arc<AtomicU64>,
    /// The outcome buffer every eval, compiled run and session call reuses, so a run never allocates
    /// a fresh 64 KiB buffer. It grows when an outcome asks for more room and keeps that room.
    scratch: RefCell<Vec<u8>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.rt != 0 {
            unsafe { ffi::ps_runtime_free(self.rt) };
        }
        // The callback boxes drop after this body runs: the runtime is already freed.
    }
}

/// A PsychoScript runtime: budgets, translation rules, host functions, namespaces, compiled programs
/// and at most one live run or session, all inside the Blood library.
///
/// It is not `Send` or `Sync`: one thread claims the handle for the duration of a call. Give each
/// thread its own runtime (see `tests/parity.rs`).
pub struct Runtime {
    handle: Rc<Handle>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime")
            .field("handle", &self.handle.rt)
            .finish()
    }
}

impl Runtime {
    /// A fresh runtime with the runtime's default budgets, no host registrations and no compiled
    /// programs.
    ///
    /// # Panics
    /// When the Blood library cannot make a handle.
    pub fn new() -> Self {
        match Self::try_new() {
            Ok(runtime) => runtime,
            Err(message) => panic!("psychoscript-blood: {message}"),
        }
    }

    /// A fresh runtime, or why the Blood library refused to make one.
    pub fn try_new() -> Result<Self, String> {
        let rt = unsafe { ffi::ps_runtime_new() };
        if rt == 0 {
            return Err("the runtime could not be created".to_owned());
        }
        Ok(Self {
            handle: Rc::new(Handle {
                rt,
                host_fns: RefCell::new(Vec::new()),
                namespaces: RefCell::new(Vec::new()),
                label_hooks: RefCell::new(Vec::new()),
                derive_hooks: RefCell::new(Vec::new()),
                timeout_ms: Arc::new(AtomicU64::new(0)),
                scratch: RefCell::new(vec![0u8; OUT_BUF_SCRATCH]),
            }),
        })
    }

    /// The `PsRuntime` handle the ABI names.
    pub fn raw(&self) -> u64 {
        self.handle.rt
    }

    /// Enables or disables opt-in erasable TypeScript stripping for this runtime.
    pub fn typescript(self, enabled: bool) -> Self {
        let code = unsafe { ffi::ps_runtime_set_typescript(self.handle.rt, u32::from(enabled)) };
        assert_eq!(code, 0, "ps_runtime_set_typescript failed with {code}");
        self
    }

    /// Installs `limits` for every later run.
    ///
    /// # Panics
    /// When the runtime refuses them (a value that is zero or out of range).
    pub fn limits(self, limits: Limits) -> Self {
        if let Err(message) = self.try_limits(limits) {
            panic!("psychoscript-blood: limits refused: {message}");
        }
        self
    }

    /// Installs `limits`, or says why the runtime refused them.
    pub fn try_limits(&self, limits: Limits) -> Result<(), String> {
        let mut flags = 0u32;
        let mut depth = 0u32;
        if limits.max_steps.is_some() {
            flags |= ffi::LIMIT_MAX_STEPS;
        }
        if limits.timeout_ms.is_some() {
            flags |= ffi::LIMIT_TIMEOUT_MS;
        }
        if limits.max_heap_bytes.is_some() {
            flags |= ffi::LIMIT_MAX_HEAP_BYTES;
        }
        if let Some(value) = limits.max_value_depth {
            let value = u32::try_from(value).map_err(|_| "max_value_depth does not fit in u32")?;
            flags |= ffi::LIMIT_MAX_VALUE_DEPTH;
            depth = value;
        }
        if limits.max_output_bytes.is_some() {
            flags |= ffi::LIMIT_MAX_OUTPUT_BYTES;
        }
        if limits.max_source_bytes.is_some() {
            flags |= ffi::LIMIT_MAX_SOURCE_BYTES;
        }
        if limits.slice_ms.is_some() {
            flags |= ffi::LIMIT_SLICE_MS;
        }
        let code = unsafe {
            ffi::ps_runtime_set_limits(
                self.raw(),
                flags,
                limits.max_steps.unwrap_or(0),
                limits.timeout_ms.unwrap_or(0),
                limits.max_heap_bytes.unwrap_or(0),
                depth,
                limits.max_output_bytes.map(|n| n as u64).unwrap_or(0),
                limits.max_source_bytes.map(|n| n as u64).unwrap_or(0),
                limits.slice_ms.unwrap_or(0),
            )
        };
        abi_result(code as i64)?;
        let mut ext_flags = 0u32;
        if limits.max_objects.is_some() {
            ext_flags |= ffi::EXT_LIMIT_MAX_OBJECTS;
        }
        if limits.max_strings.is_some() {
            ext_flags |= ffi::EXT_LIMIT_MAX_STRINGS;
        }
        if limits.max_result_bytes.is_some() {
            ext_flags |= ffi::EXT_LIMIT_MAX_RESULT_BYTES;
        }
        if limits.max_array_length.is_some() {
            ext_flags |= ffi::EXT_LIMIT_MAX_ARRAY_LENGTH;
        }
        let ext_code = unsafe {
            ffi::ps_runtime_set_limits_ext(
                self.raw(),
                ext_flags,
                limits.max_objects.map(|n| n as u64).unwrap_or(0),
                limits.max_strings.map(|n| n as u64).unwrap_or(0),
                limits.max_result_bytes.map(|n| n as u64).unwrap_or(0),
                limits.max_array_length.map(|n| n as u64).unwrap_or(0),
            )
        };
        abi_result(ext_code as i64)?;
        let mo = limits.names.max_objects.unwrap_or("").as_bytes();
        let ms = limits.names.max_strings.unwrap_or("").as_bytes();
        let mh = limits.names.max_heap_bytes.unwrap_or("").as_bytes();
        let mr = limits.names.max_result_bytes.unwrap_or("").as_bytes();
        let names_code = unsafe {
            ffi::ps_runtime_set_limit_names(
                self.raw(),
                mo.as_ptr(),
                mo.len(),
                ms.as_ptr(),
                ms.len(),
                mh.as_ptr(),
                mh.len(),
                mr.as_ptr(),
                mr.len(),
            )
        };
        abi_result(names_code as i64)?;
        // The Blood VM enforces `timeout_ms` on its own; an async host body runs outside it, so
        // the same deadline bounds `block_on_with_timeout`.
        self.handle
            .timeout_ms
            .store(limits.timeout_ms.unwrap_or(0), Ordering::Relaxed);
        Ok(())
    }

    /// Sets how host calls translate program functions and promises.
    ///
    /// # Panics
    /// When the runtime refuses the rules.
    pub fn translate(self, translate: Translate) -> Self {
        if let Err(message) = self.try_translate(translate) {
            panic!("psychoscript-blood: translate refused: {message}");
        }
        self
    }

    /// Sets the translation rules, or says why the runtime refused them.
    pub fn try_translate(&self, translate: Translate) -> Result<(), String> {
        let code = unsafe {
            ffi::ps_runtime_set_translate(
                self.raw(),
                translate.functions.code(),
                translate.promises.code(),
            )
        };
        abi_result(code as i64)
    }

    /// Registers `function` as the global `name` every later run installs.
    ///
    /// # Panics
    /// When the runtime refuses the registration (a closed handle, an empty name).
    pub fn host_fn(self, name: &str, function: HostFunction) -> Self {
        if let Err(message) = self.try_host_fn(name, function) {
            panic!("psychoscript-blood: host function {name:?} refused: {message}");
        }
        self
    }

    /// Registers a host function, or says why the runtime refused it.
    pub fn try_host_fn(&self, name: &str, function: HostFunction) -> Result<(), String> {
        // `HOST_FLAG_IDEMPOTENT` lets Blood repeat a call whose answer needed more room than its
        // buffer. The answer cache serves that repeat, so the body runs exactly once: the flag
        // describes the retry, not the host's own side effects.
        let flags = ffi::HOST_FLAG_IDEMPOTENT
            | if function.durable {
                ffi::HOST_FLAG_DURABLE | ffi::HOST_FLAG_ASYNC
            } else if function.async_fn.is_some() {
                ffi::HOST_FLAG_ASYNC
            } else {
                ffi::HOST_FLAG_SYNC
            };
        let length = function.length;
        let binding = Box::new(HostBinding {
            function,
            cache: AnswerCache::new(),
            timeout_ms: Arc::clone(&self.handle.timeout_ms),
        });
        let user_data = (&*binding as *const HostBinding) as usize as u64;
        let callback = host_invoke_trampoline as *const () as usize as u64;
        let code = unsafe {
            ffi::ps_runtime_register_host_fn(
                self.raw(),
                name.as_ptr(),
                name.len(),
                length,
                flags,
                callback,
                user_data,
            )
        };
        abi_result(code as i64)?;
        self.handle.host_fns.borrow_mut().push(binding);
        Ok(())
    }

    /// Registers `namespace` as the global `name` every later run installs.
    ///
    /// # Panics
    /// When the runtime refuses the registration.
    pub fn namespace(self, name: &str, namespace: Namespace) -> Self {
        if let Err(message) = self.try_namespace(name, namespace) {
            panic!("psychoscript-blood: namespace {name:?} refused: {message}");
        }
        self
    }

    /// Registers a namespace, or says why the runtime refused it.
    pub fn try_namespace(&self, name: &str, namespace: Namespace) -> Result<(), String> {
        let binding = Box::new(NamespaceBinding {
            name: name.to_owned(),
            namespace,
            cache: AnswerCache::new(),
        });
        let user_data = (&*binding as *const NamespaceBinding) as usize as u64;
        let keys = ns_keys_trampoline as *const () as usize as u64;
        let call = ns_call_trampoline as *const () as usize as u64;
        let code = unsafe {
            ffi::ps_runtime_register_namespace(
                self.raw(),
                name.as_ptr(),
                name.len(),
                keys,
                call,
                call,
                user_data,
            )
        };
        abi_result(code as i64)?;
        self.handle.namespaces.borrow_mut().push(binding);
        Ok(())
    }

    /// Installs the static bindings (a JSON object) every later run installs as globals.
    ///
    /// # Panics
    /// When the value is not an object or the runtime refuses it.
    /// Enables value labels and installs a control-flow decision hook.
    pub fn label_hook(self, hook: impl Fn(&str) -> LabelVerdict + 'static) -> Self {
        let boxed = Box::new(LabelHookBinding { cb: Box::new(hook) });
        let user_data = (&*boxed as *const LabelHookBinding) as u64;
        self.handle.label_hooks.borrow_mut().push(boxed);
        let rc = unsafe {
            ffi::ps_runtime_set_label_hook(
                self.handle.rt,
                1,
                label_decide_trampoline as *const () as usize as u64,
                user_data,
            )
        };
        assert_eq!(rc, 0, "ps_runtime_set_label_hook failed: {rc}");
        self
    }

    /// Configures picked label prefixes and installs a derivation hook.
    pub fn derive_hook(
        self,
        pick_prefixes: &[&str],
        hook: impl Fn(&str) -> DerivedVerdict + 'static,
    ) -> Self {
        let json = serde_json::to_string(pick_prefixes).expect("serialize pick prefixes");
        let boxed = Box::new(DeriveHookBinding { cb: Box::new(hook) });
        let user_data = (&*boxed as *const DeriveHookBinding) as u64;
        self.handle.derive_hooks.borrow_mut().push(boxed);
        let rc = unsafe {
            ffi::ps_runtime_set_derive_hook(
                self.handle.rt,
                json.as_ptr(),
                json.len(),
                label_derive_trampoline as *const () as usize as u64,
                user_data,
            )
        };
        assert_eq!(rc, 0, "ps_runtime_set_derive_hook failed: {rc}");
        self
    }

    /// Enables `psychoscript-std` (`env`, `fs`, `process`, `crypto`, `sealedBox`, `fetch`, `time`).
    pub fn enable_std(self, opts: &StdOptions) -> Self {
        let json = serde_json::to_string(opts).expect("serialize StdOptions");
        let rc =
            unsafe { ffi::ps_runtime_enable_std(self.handle.rt, json.as_ptr(), json.len(), 0, 0) };
        assert_eq!(rc, 0, "ps_runtime_enable_std failed: {rc}");
        self
    }

    pub fn bindings(self, bindings: impl Into<Json>) -> Self {
        let json = bindings.into();
        assert!(
            json.is_object(),
            "psychoscript-blood: bindings must be a JSON object"
        );
        let text = serde_json::to_string(&json).expect("a JSON value serializes");
        let code =
            unsafe { ffi::ps_runtime_set_bindings_json(self.raw(), text.as_ptr(), text.len()) };
        assert_eq!(code, 0, "psychoscript-blood: bindings refused: {code}");
        self
    }

    /// Runs `source` once on a fresh VM.
    pub fn execute(&self, source: &str) -> Outcome {
        match self.try_execute(source) {
            Ok(outcome) => outcome,
            Err(message) => Outcome::failure("ExecutionFailure", message),
        }
    }

    /// Runs `source` once, or says why the ABI refused the call.
    pub fn try_execute(&self, source: &str) -> Result<Outcome, String> {
        let bytes = source.as_bytes();
        self.eval_outcome(|out, len| unsafe {
            ffi::ps_runtime_eval(self.raw(), bytes.as_ptr(), bytes.len(), out, len)
        })
    }

    /// Runs `source` as [`Runtime::execute`] and wraps the outcome in a [`Run`].
    pub fn run(&self, source: &str) -> Run {
        Run {
            outcome: self.execute(source),
        }
    }

    /// Compiles `source` into a program image this runtime can run again.
    pub fn compile(&self, source: &str) -> Result<Program, Diagnostic> {
        let bytes = source.as_bytes();
        let code = unsafe { ffi::ps_runtime_compile(self.raw(), bytes.as_ptr(), bytes.len()) };
        if code >= 0 {
            return Ok(Program {
                id: code as u32,
                runtime: self.raw(),
            });
        }
        if code == ffi::PS_ERR_ARG
            && let Ok(outcome) = self.last_outcome()
            && let Err(diagnostic) = outcome.result
        {
            return Err(diagnostic);
        }
        Err(Diagnostic::new("ExecutionFailure", abi_message(code)))
    }

    /// Runs compiled program `program` on a fresh VM.
    pub fn execute_compiled(&self, program: &Program) -> Outcome {
        if program.runtime != self.raw() {
            return Outcome::failure(
                "ExecutionFailure",
                "the program was compiled by another runtime",
            );
        }
        let id = program.id;
        match self.eval_outcome(|out, len| unsafe {
            ffi::ps_runtime_eval_compiled(self.raw(), id, out, len)
        }) {
            Ok(outcome) => outcome,
            Err(message) => Outcome::failure("ExecutionFailure", message),
        }
    }

    /// Runs `source`, suspending on a durable host call instead of failing it.
    ///
    /// A suspended run is answered with [`Runtime::resume_call`], saved with [`Runtime::to_bytes`],
    /// or dropped.
    pub fn execute_resumable(&self, source: &str) -> Outcome {
        let bytes = source.as_bytes();
        match self.eval_outcome(|out, len| unsafe {
            ffi::ps_runtime_eval_resumable(self.raw(), bytes.as_ptr(), bytes.len(), out, len)
        }) {
            Ok(outcome) => outcome,
            Err(message) => Outcome::failure("ExecutionFailure", message),
        }
    }

    /// The host call the suspended run waits for, when there is one.
    pub fn pending_call(&self) -> Option<PendingCall> {
        let bytes = self
            .read_bytes(|out, len| unsafe { ffi::ps_runtime_pending_call(self.raw(), out, len) })
            .ok()?;
        if bytes.is_empty() {
            return None;
        }
        let json: Json = serde_json::from_slice(&bytes).ok()?;
        parse_pending(&json)
    }

    /// Answers the suspended run's call `call_id` and continues it: `Ok` is the call's value,
    /// `Err` is what it failed with.
    pub fn resume_call(&self, call_id: u64, result: Result<Json, HostError>) -> Outcome {
        let (is_err, kind, payload) = match result {
            Ok(value) => (
                0u32,
                String::new(),
                serde_json::to_string(&value).unwrap_or_default(),
            ),
            Err(error) => (
                1u32,
                error.kind,
                serde_json::to_string(&error.message).unwrap_or_default(),
            ),
        };
        let kind_bytes = kind.as_bytes();
        let value_bytes = payload.as_bytes();
        match self.eval_outcome(|out, len| unsafe {
            ffi::ps_runtime_resume_call(
                self.raw(),
                call_id,
                is_err,
                kind_bytes.as_ptr(),
                kind_bytes.len(),
                value_bytes.as_ptr(),
                value_bytes.len(),
                out,
                len,
            )
        }) {
            Ok(outcome) => outcome,
            Err(message) => Outcome::failure("ExecutionFailure", message),
        }
    }

    /// The active run's snapshot bytes (`PSB1` wire format), for [`Runtime::from_bytes`].
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        self.read_bytes(|out, len| unsafe {
            ffi::ps_runtime_snapshot_to_bytes(self.raw(), out, len)
        })
    }

    /// Restores a run from [`Runtime::to_bytes`]'s bytes, re-attaching this runtime's host
    /// registrations.
    pub fn from_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        let code =
            unsafe { ffi::ps_runtime_snapshot_from_bytes(self.raw(), bytes.as_ptr(), bytes.len()) };
        abi_result(code as i64)
    }

    /// Restores a saved session onto this runtime (preserving its label hooks, host bindings, and std config).
    pub fn restore_session(&mut self, bytes: &[u8]) -> Result<Session, String> {
        self.from_bytes(bytes)?;
        Ok(Session {
            handle: Rc::clone(&self.handle),
        })
    }

    /// Starts a session: runs `source`, whose top-level value becomes the exports [`Session`] calls
    /// functions on, and keeps the run.
    ///
    /// The returned outcome reports `null` on success: a session's result is callable state, not data.
    pub fn session(&self, source: &str) -> (Session, Outcome) {
        let bytes = source.as_bytes();
        let outcome = match self.eval_outcome(|out, len| unsafe {
            ffi::ps_session_start(self.raw(), bytes.as_ptr(), bytes.len(), out, len)
        }) {
            Ok(outcome) => outcome,
            Err(message) => Outcome::failure("ExecutionFailure", message),
        };
        (
            Session {
                handle: Rc::clone(&self.handle),
            },
            outcome,
        )
    }

    /// The bytes the active run's reachable heap occupies.
    pub fn heap_bytes(&self) -> u64 {
        unsafe { ffi::ps_runtime_heap_bytes(self.raw()) }
    }

    /// Collects the active run's garbage and answers the measured heap size afterwards.
    pub fn gc_collect(&self) -> u64 {
        unsafe { ffi::ps_runtime_gc_collect(self.raw()) }
    }

    /// The last outcome's envelope, without running anything.
    fn last_outcome(&self) -> Result<Outcome, String> {
        self.eval_outcome(|out, len| unsafe { ffi::ps_runtime_last_outcome(self.raw(), out, len) })
    }

    /// Calls `op` with the handle's scratch buffer and parses the outcome envelope it wrote, growing
    /// once through `ps_runtime_last_outcome` when the buffer was too small (never running anything
    /// twice). The buffer is reused across calls, so an execute allocates none.
    fn eval_outcome<F>(&self, op: F) -> Result<Outcome, String>
    where
        F: FnMut(*mut u8, usize) -> i64,
    {
        eval_outcome_on(&self.handle, op)
    }

    /// Runs `op`, growing its output buffer until everything fits.
    fn read_bytes<F>(&self, op: F) -> Result<Vec<u8>, String>
    where
        F: FnMut(*mut u8, usize) -> i64,
    {
        read_bytes_growing(op)
    }
}

/// Calls `op` with `handle`'s scratch buffer and parses the outcome envelope it wrote. The buffer
/// belongs to the handle, so a run reuses the room the run before it asked for.
fn eval_outcome_on<F>(handle: &Handle, op: F) -> Result<Outcome, String>
where
    F: FnMut(*mut u8, usize) -> i64,
{
    match handle.scratch.try_borrow_mut() {
        Ok(mut scratch) => eval_outcome_with(handle.rt, &mut scratch, op),
        // A host callback re-entered the runtime on this thread and holds the scratch buffer: run
        // with a buffer of its own rather than panic on the double borrow.
        Err(_) => eval_outcome_with(handle.rt, &mut Vec::new(), op),
    }
}

/// Runs `op`, growing its output buffer until everything fits, and answers the bytes it wrote.
fn read_bytes_growing<F>(mut op: F) -> Result<Vec<u8>, String>
where
    F: FnMut(*mut u8, usize) -> i64,
{
    let mut buffer = vec![0u8; OUT_BUF_INITIAL];
    for _ in 0..GROW_ATTEMPTS {
        let code = op(buffer.as_mut_ptr(), buffer.len());
        if code < 0 {
            return Err(abi_message(code));
        }
        let needed = code as usize;
        if needed <= buffer.len() {
            buffer.truncate(needed);
            return Ok(buffer);
        }
        buffer.resize(needed, 0);
    }
    Err("the output did not fit in its buffer".to_owned())
}

/// Runs `op` with `buffer`, growing it through `ps_runtime_last_outcome` until the outcome fits, and
/// parses the envelope it wrote. `buffer` keeps the room a large outcome asked for, so the next
/// call starts where this one ended.
fn eval_outcome_with<F>(rt: u64, buffer: &mut Vec<u8>, mut op: F) -> Result<Outcome, String>
where
    F: FnMut(*mut u8, usize) -> i64,
{
    if buffer.len() < OUT_BUF_SCRATCH {
        buffer.resize(OUT_BUF_SCRATCH, 0);
    }
    let mut code = op(buffer.as_mut_ptr(), buffer.len());
    for _ in 0..GROW_ATTEMPTS {
        if code < 0 {
            return Err(abi_message(code));
        }
        if (code as usize) <= buffer.len() {
            break;
        }
        buffer.resize(code as usize, 0);
        code = unsafe { ffi::ps_runtime_last_outcome(rt, buffer.as_mut_ptr(), buffer.len()) };
    }
    if code < 0 {
        return Err(abi_message(code));
    }
    let len = (code as usize).min(buffer.len());
    parse_envelope(&buffer[..len])
}

/// A compiled program image, from [`Runtime::compile`]. It belongs to the runtime that compiled it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Program {
    id: u32,
    runtime: u64,
}

impl Program {
    /// The program id the runtime stores it under.
    pub fn id(&self) -> u32 {
        self.id
    }
}

/// A session: a run kept between calls, whose exports [`Session::call`] runs. It shares its runtime's
/// handle with the [`Runtime`] that started it, and keeps the runtime alive while it lives.
#[derive(Clone)]
pub struct Session {
    handle: Rc<Handle>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("handle", &self.handle.rt)
            .finish()
    }
}

impl Session {
    /// Calls the export `name` with `args` (a JSON array).
    ///
    /// # Panics
    /// When `args` is not a JSON array.
    pub fn call(&self, name: &str, args: &Json) -> Outcome {
        assert!(
            args.is_array(),
            "psychoscript-blood: session arguments must be a JSON array"
        );
        let text = serde_json::to_string(args).expect("a JSON value serializes");
        let name = name.as_bytes();
        let text = text.as_bytes();
        match self.eval_outcome(|out, len| unsafe {
            ffi::ps_session_call(
                self.handle.rt,
                name.as_ptr(),
                name.len(),
                text.as_ptr(),
                text.len(),
                out,
                len,
            )
        }) {
            Ok(outcome) => outcome,
            Err(message) => Outcome::failure("ExecutionFailure", message),
        }
    }

    /// Calls `name` with arguments given as host values.
    pub fn call_values(&self, name: &str, args: impl IntoIterator<Item = HostValue>) -> Outcome {
        let args = Json::Array(args.into_iter().map(|value| value.to_json()).collect());
        self.call(name, &args)
    }

    /// Evaluates module `source` inside the session, keeping its heap and exports.
    pub fn eval_module(&self, name: &str, source: &str) -> Outcome {
        let name = name.as_bytes();
        let source = source.as_bytes();
        match self.eval_outcome(|out, len| unsafe {
            ffi::ps_session_eval_module(
                self.handle.rt,
                name.as_ptr(),
                name.len(),
                source.as_ptr(),
                source.len(),
                out,
                len,
            )
        }) {
            Ok(outcome) => outcome,
            Err(message) => Outcome::failure("ExecutionFailure", message),
        }
    }

    /// The session's state between calls, as [`Runtime::from_bytes`] restores it.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        self.read_bytes(|out, len| unsafe {
            ffi::ps_runtime_snapshot_to_bytes(self.handle.rt, out, len)
        })
    }

    /// Restores a session from [`Session::to_bytes`]'s bytes in a fresh runtime.
    pub fn from_bytes(bytes: &[u8]) -> Result<Session, Diagnostic> {
        let mut runtime = Runtime::new();
        match runtime.from_bytes(bytes) {
            Ok(()) => Ok(Session {
                handle: Rc::clone(&runtime.handle),
            }),
            Err(message) => Err(Diagnostic::new("ExecutionFailure", message)),
        }
    }

    /// The bytes the session's reachable heap occupies.
    pub fn heap_bytes(&self) -> u64 {
        unsafe { ffi::ps_runtime_heap_bytes(self.handle.rt) }
    }

    fn eval_outcome<F>(&self, op: F) -> Result<Outcome, String>
    where
        F: FnMut(*mut u8, usize) -> i64,
    {
        eval_outcome_on(&self.handle, op)
    }

    fn read_bytes<F>(&self, op: F) -> Result<Vec<u8>, String>
    where
        F: FnMut(*mut u8, usize) -> i64,
    {
        read_bytes_growing(op)
    }
}

/// [`Runtime::to_bytes`], as a free function.
pub fn to_bytes(runtime: &Runtime) -> Result<Vec<u8>, String> {
    runtime.to_bytes()
}

/// [`Runtime::from_bytes`], as a free function.
pub fn from_bytes(runtime: &mut Runtime, bytes: &[u8]) -> Result<(), String> {
    runtime.from_bytes(bytes)
}

// ---------------------------------------------------------------------------
// The conformance `tools` namespace
// ---------------------------------------------------------------------------

/// The `tools` host namespace of `rust/conformance/reference.rs` and the Rust bench drivers:
///
/// - `keys("")` is `["echo", "fail", "git", "upload"]`, `keys("git")` is `["status"]`, and a
///   function's path names nothing; any other path fails with `NotFound` and
///   `No namespace at tools.<path>.`
/// - `echo` gives its first argument's own `id` when that argument is an object, else `null`.
/// - `fail` fails with the host failure `HostFailure` and `boom`.
/// - `git.status` gives `{branch: "main", dirty: true}`.
/// - `upload` sums the bytes of a typed array (read in place through [`TypedArray`]), or of a plain
///   array's numbers as float32 bytes, modulo 1000003.
/// - any other function path fails with `NotFound` and `No function at tools.<path>.`
pub fn reference_tools_namespace() -> Namespace {
    Namespace::new(
        |path| match path {
            "" => Ok(vec![
                "echo".to_owned(),
                "fail".to_owned(),
                "git".to_owned(),
                "upload".to_owned(),
            ]),
            "git" => Ok(vec!["status".to_owned()]),
            "echo" | "fail" | "upload" | "git.status" => Ok(Vec::new()),
            other => Err(HostError::not_found(format!(
                "No namespace at tools.{other}."
            ))),
        },
        |path, args, lent| match path {
            "echo" => Ok(match args.first() {
                Some(HostValue::Object(fields)) => fields
                    .iter()
                    .find(|(key, _)| key == "id")
                    .map_or(HostValue::Null, |(_, value)| value.clone()),
                _ => HostValue::Null,
            }),
            "fail" => Err(HostError::host("boom")),
            "git.status" => Ok(HostValue::object([
                ("branch", HostValue::from("main")),
                ("dirty", HostValue::Bool(true)),
            ])),
            "upload" => Ok(HostValue::Number(upload_sum(&args, lent) % 1_000_003.0)),
            other => Err(HostError::not_found(format!(
                "No function at tools.{other}."
            ))),
        },
    )
    // Zero-allocation fast path for simple JSON arguments (primitives and flat objects) and lent
    // typed arrays: falls back to the general closure above for nested arrays/objects or escapes.
    .with_borrowed(|path, args, fields, lent| match path {
        "echo" => match args.first().copied() {
            Some(BorrowedValue::Object(start, end)) => {
                let mut found = BorrowedValue::Null;
                for &(key, value) in &fields[start..end] {
                    if key == "id" {
                        // A nested object answer falls back to the owned serializer path.
                        if matches!(value, BorrowedValue::Object(_, _)) {
                            return None;
                        }
                        found = value;
                        break;
                    }
                }
                Some(Ok(found))
            }
            _ => Some(Ok(BorrowedValue::Null)),
        },
        "fail" => Some(Err(HostError::host("boom"))),
        "upload" => {
            let typed = lent?;
            Some(Ok(BorrowedValue::Number(
                (sum_bytes_fast(typed.bytes) % 1_000_003) as f64,
            )))
        }
        _ => None,
    })
    // `upload` reads a lent typed array in place and never looks at `args[0]`, so a call of this
    // namespace skips copying the borrowed bytes into the arguments.
    .lend_only()
}

/// Safe SWAR byte sum: processes 32 bytes per iteration into 16-bit lane accumulators (drained
/// every 255 iterations, where `255 * 255 = 65025 <= u16::MAX`), yielding the exact `u64` sum.
fn sum_bytes_fast(bytes: &[u8]) -> u64 {
    const MASK_LO: u64 = 0x00FF_00FF_00FF_00FF;
    let mut total: u64 = 0;
    let (blocks, rem) = bytes.as_chunks::<32>();
    let mut c_iter = blocks.iter();
    loop {
        let mut lo0: u64 = 0;
        let mut hi0: u64 = 0;
        let mut lo1: u64 = 0;
        let mut hi1: u64 = 0;
        let mut lo2: u64 = 0;
        let mut hi2: u64 = 0;
        let mut lo3: u64 = 0;
        let mut hi3: u64 = 0;
        let mut n = 0usize;
        while n < 255 {
            let Some(block) = c_iter.next() else {
                break;
            };
            let w0 = u64::from_le_bytes(block[0..8].try_into().unwrap());
            let w1 = u64::from_le_bytes(block[8..16].try_into().unwrap());
            let w2 = u64::from_le_bytes(block[16..24].try_into().unwrap());
            let w3 = u64::from_le_bytes(block[24..32].try_into().unwrap());
            lo0 += w0 & MASK_LO;
            hi0 += (w0 >> 8) & MASK_LO;
            lo1 += w1 & MASK_LO;
            hi1 += (w1 >> 8) & MASK_LO;
            lo2 += w2 & MASK_LO;
            hi2 += (w2 >> 8) & MASK_LO;
            lo3 += w3 & MASK_LO;
            hi3 += (w3 >> 8) & MASK_LO;
            n += 1;
        }
        if n == 0 {
            break;
        }
        for acc in [lo0, hi0, lo1, hi1, lo2, hi2, lo3, hi3] {
            total += (acc & 0xFFFF)
                + ((acc >> 16) & 0xFFFF)
                + ((acc >> 32) & 0xFFFF)
                + ((acc >> 48) & 0xFFFF);
        }
        if n < 255 {
            break;
        }
    }
    for &b in rem {
        total += u64::from(b);
    }
    total
}

/// `tools.upload`'s sum: a lent typed array's bytes in place, else a typed-array copy, else a plain
/// array's numbers as little-endian float32.
fn upload_sum(args: &[HostValue], lent: Option<TypedArray<'_>>) -> f64 {
    if let Some(typed) = lent {
        return sum_bytes_fast(typed.bytes) as f64;
    }
    match args.first() {
        Some(HostValue::TypedBytes { bytes, .. }) => sum_bytes_fast(bytes) as f64,
        Some(HostValue::Array(items)) => items
            .iter()
            .flat_map(|item| {
                let n = item.as_f64().unwrap_or(f64::NAN);
                (n as f32).to_le_bytes()
            })
            .map(|byte| byte as u64)
            .sum::<u64>() as f64,
        _ => 0.0,
    }
}

// ---------------------------------------------------------------------------
// The C callbacks
// ---------------------------------------------------------------------------

/// What a host function's body answered.
enum HostAnswer {
    Value(HostValue),
    Suspend,
}

/// Runs a host function's body: a durable function never runs, an async one is driven to its end
/// under the run's remaining `timeout_ms`, a sync one reads a lent typed array in place.
fn answer_host(
    function: &HostFunction,
    args: Vec<HostValue>,
    lent: Option<TypedArray<'_>>,
    timeout_ms: Option<u64>,
) -> Result<HostAnswer, HostError> {
    if function.durable {
        return Ok(HostAnswer::Suspend);
    }
    if let Some(body) = &function.async_fn {
        return Ok(HostAnswer::Value(block_on_with_timeout(
            body(args),
            timeout_ms,
        )??));
    }
    if let Some(body) = &function.sync {
        return Ok(HostAnswer::Value(body(args, lent)?));
    }
    Err(HostError::new(
        "TypeError",
        "This host function has no body.",
    ))
}

/// The `timeout_ms` a binding's async calls are bounded by, `None` when the run has no deadline.
fn binding_timeout(binding: &HostBinding) -> Option<u64> {
    match binding.timeout_ms.load(Ordering::Relaxed) {
        0 => None,
        millis => Some(millis),
    }
}

unsafe extern "C" fn host_invoke_trampoline(
    user_data: u64,
    call_id: u64,
    _path_ptr: *const u8,
    _path_len: usize,
    args_ptr: *const u8,
    args_len: usize,
    lent_ptr: *const u8,
    lent_len: usize,
    lent_elem_kind: u32,
    out_ptr: *mut u8,
    out_len: usize,
) -> i64 {
    // SAFETY: `out_ptr`/`out_len` is the buffer Blood owns for the duration of this call, and it is
    // also where a caught panic's message goes below.
    let out: &mut [u8] = unsafe { out_bytes(out_ptr, out_len) };
    // A host body is arbitrary Rust: a panic in it must become a callback error, never an unwind
    // across this `extern "C"` frame (which aborts the whole process).
    let answered = std::panic::catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user_data` is the `HostBinding` box `Runtime::try_host_fn` keeps alive for the
        // runtime's life; Blood passes back exactly what was registered, and never calls after the free.
        let binding: &HostBinding = unsafe { &*(user_data as *const HostBinding) };
        if let Some(bytes) = take_cached(&binding.cache, call_id, out.len()) {
            return write_out(out, &bytes, false);
        }
        let args: &[u8] = unsafe { view(args_ptr, args_len) };
        let mut values = parse_host_args(args);
        let lent = lend(lent_ptr, lent_len, lent_elem_kind);
        if let Some(typed) = lent {
            let copy = HostValue::TypedBytes {
                elem_kind: typed.elem_kind,
                bytes: typed.bytes.to_vec(),
            };
            if values.is_empty() {
                values.push(copy);
            } else {
                values[0] = copy;
            }
        }
        let timeout_ms = binding_timeout(binding);
        match answer_host(&binding.function, values, lent, timeout_ms) {
            Ok(HostAnswer::Suspend) => {
                clear_cached(&binding.cache);
                ffi::PS_CB_SUSPEND
            }
            Ok(HostAnswer::Value(value)) => {
                write_host_value_json_out(out, &binding.cache, call_id, &value)
            }
            Err(error) => {
                clear_cached(&binding.cache);
                write_host_error(out, &error)
            }
        }
    }));
    match answered {
        Ok(code) => code,
        Err(payload) => write_host_panic(out, &payload),
    }
}

unsafe extern "C" fn ns_keys_trampoline(
    user_data: u64,
    path_ptr: *const u8,
    path_len: usize,
    out_ptr: *mut u8,
    out_len: usize,
) -> i64 {
    // SAFETY: as in `host_invoke_trampoline`: the namespace box outlives the registration.
    let out: &mut [u8] = unsafe { out_bytes(out_ptr, out_len) };
    let answered = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let binding: &NamespaceBinding = unsafe { &*(user_data as *const NamespaceBinding) };
        let raw: &[u8] = unsafe { view(path_ptr, path_len) };
        let raw_text = parse_path(raw);
        let path = relative_path(&binding.name, &raw_text);
        // `keys` has no call id in the ABI, so its answer is cached under the path it names.
        let key = keys_cache_key(path.as_bytes());
        if let Some(bytes) = take_cached(&binding.cache, key, out.len()) {
            return write_out(out, &bytes, false);
        }
        match (binding.namespace.keys)(path) {
            Ok(keys) => write_cached_json_out(out, &binding.cache, key, &keys),
            Err(error) => {
                clear_cached(&binding.cache);
                write_host_error(out, &error)
            }
        }
    }));
    match answered {
        Ok(code) => code,
        Err(payload) => write_host_panic(out, &payload),
    }
}

unsafe extern "C" fn ns_call_trampoline(
    user_data: u64,
    call_id: u64,
    path_ptr: *const u8,
    path_len: usize,
    args_ptr: *const u8,
    args_len: usize,
    lent_ptr: *const u8,
    lent_len: usize,
    lent_elem_kind: u32,
    out_ptr: *mut u8,
    out_len: usize,
) -> i64 {
    // SAFETY: as in `host_invoke_trampoline`.
    let out: &mut [u8] = unsafe { out_bytes(out_ptr, out_len) };
    let answered = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let binding: &NamespaceBinding = unsafe { &*(user_data as *const NamespaceBinding) };
        if let Some(bytes) = take_cached(&binding.cache, call_id, out.len()) {
            return write_out(out, &bytes, false);
        }
        let raw: &[u8] = unsafe { view(path_ptr, path_len) };
        let args: &[u8] = unsafe { view(args_ptr, args_len) };
        // The path is borrowed from the callback's own bytes for the call, never copied: a
        // namespace path is UTF-8, so `parse_path` hands back a borrow of the text Blood passed.
        let raw_text = parse_path(raw);
        let path = relative_path(&binding.name, &raw_text);
        let lent = lend(lent_ptr, lent_len, lent_elem_kind);
        if let Some(borrowed_fn) = binding.namespace.call_borrowed.as_ref()
            && (lent.is_none() || binding.namespace.skip_lend_copy)
        {
            let mut vals_buf = [BorrowedValue::Null; 4];
            let mut fields_buf = [("", BorrowedValue::Null); 8];
            if let Some((nvals, nfields)) =
                parse_borrowed_args_stack(args, &mut vals_buf, &mut fields_buf)
                && let Some(res) =
                    borrowed_fn(path, &vals_buf[..nvals], &fields_buf[..nfields], lent)
            {
                match res {
                    Ok(value) => {
                        let mut pos = 0usize;
                        if write_borrowed_value_fast(out, &mut pos, value) {
                            clear_cached(&binding.cache);
                            return pos as i64;
                        }
                    }
                    Err(error) => {
                        clear_cached(&binding.cache);
                        return write_host_error(out, &error);
                    }
                }
            }
        }
        let mut values = parse_host_args(args);
        // A namespace that reads a lent typed array only through `TypedArray` never looks at
        // `args[0]`, so it skips copying the borrowed bytes into the arguments.
        if let Some(typed) = lent
            && !binding.namespace.skip_lend_copy
        {
            let copy = HostValue::TypedBytes {
                elem_kind: typed.elem_kind,
                bytes: typed.bytes.to_vec(),
            };
            if values.is_empty() {
                values.push(copy);
            } else {
                values[0] = copy;
            }
        }
        match (binding.namespace.call)(path, values, lent) {
            Ok(value) => write_host_value_json_out(out, &binding.cache, call_id, &value),
            Err(error) => {
                clear_cached(&binding.cache);
                write_host_error(out, &error)
            }
        }
    }));
    match answered {
        Ok(code) => code,
        Err(payload) => write_host_panic(out, &payload),
    }
}

/// A typed array the program lent to a synchronous call, when it lent one. Blood passes
/// `ffi::HOST_NO_LEND_KIND` when it lent nothing.
fn lend<'a>(ptr: *const u8, len: usize, elem_kind: u32) -> Option<TypedArray<'a>> {
    if elem_kind == ffi::HOST_NO_LEND_KIND {
        return None;
    }
    // SAFETY: Blood lent `len` valid bytes at `ptr` for the duration of this callback.
    let bytes = unsafe { view(ptr, len) };
    Some(TypedArray::new(elem_kind, bytes))
}

/// Stack-only borrowed JSON argument reader for simple host calls (up to 4 arguments and 8 total
/// flat object fields, printable ASCII strings without escapes, and i64-exact integers). Zero heap
/// allocations; returns `None` on any complex shape so the general reader handles it.
fn parse_borrowed_args_stack<'a>(
    bytes: &'a [u8],
    vals_out: &mut [BorrowedValue<'a>; 4],
    fields_out: &mut [(&'a str, BorrowedValue<'a>); 8],
) -> Option<(usize, usize)> {
    if bytes == b"[]" {
        return Some((0, 0));
    }
    if bytes == b"[null]" {
        vals_out[0] = BorrowedValue::Null;
        return Some((1, 0));
    }
    let mut cur = ArgsJson { bytes, pos: 0 };
    cur.skip_ws();
    if cur.peek()? != b'[' {
        return None;
    }
    cur.pos += 1;
    let mut nvals = 0usize;
    let mut nfields = 0usize;
    cur.skip_ws();
    if cur.peek()? == b']' {
        cur.pos += 1;
    } else {
        loop {
            cur.skip_ws();
            if nvals >= vals_out.len() {
                return None;
            }
            vals_out[nvals] = parse_borrowed_value(&mut cur, fields_out, &mut nfields, false)?;
            nvals += 1;
            cur.skip_ws();
            match cur.peek()? {
                b',' => cur.pos += 1,
                b']' => {
                    cur.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    cur.skip_ws();
    (cur.pos == bytes.len()).then_some((nvals, nfields))
}

fn parse_borrowed_str<'a>(cur: &mut ArgsJson<'a>) -> Option<&'a str> {
    if cur.peek()? != b'"' {
        return None;
    }
    cur.pos += 1;
    let start = cur.pos;
    loop {
        let byte = cur.peek()?;
        if byte == b'"' {
            let text = std::str::from_utf8(cur.bytes.get(start..cur.pos)?).ok()?;
            cur.pos += 1;
            return Some(text);
        }
        if byte == b'\\' || !(0x20..0x80).contains(&byte) {
            return None;
        }
        cur.pos += 1;
    }
}

fn parse_borrowed_value<'a>(
    cur: &mut ArgsJson<'a>,
    fields_out: &mut [(&'a str, BorrowedValue<'a>); 8],
    nfields: &mut usize,
    in_object: bool,
) -> Option<BorrowedValue<'a>> {
    match cur.peek()? {
        b'n' => {
            cur.literal(b"null")?;
            Some(BorrowedValue::Null)
        }
        b't' => {
            cur.literal(b"true")?;
            Some(BorrowedValue::Bool(true))
        }
        b'f' => {
            cur.literal(b"false")?;
            Some(BorrowedValue::Bool(false))
        }
        b'"' => Some(BorrowedValue::Str(parse_borrowed_str(cur)?)),
        b'-' | b'0'..=b'9' => Some(BorrowedValue::Number(cur.number()?)),
        b'{' if !in_object => {
            cur.pos += 1;
            let start = *nfields;
            cur.skip_ws();
            if cur.peek()? == b'}' {
                cur.pos += 1;
                return Some(BorrowedValue::Object(start, start));
            }
            loop {
                cur.skip_ws();
                let key = parse_borrowed_str(cur)?;
                // Let the general reader handle typed-array and labeled-value marker objects.
                if key == "$typed" || key == "typed" || key == "__ps_labeled" {
                    return None;
                }
                cur.skip_ws();
                if cur.peek()? != b':' {
                    return None;
                }
                cur.pos += 1;
                cur.skip_ws();
                let val = parse_borrowed_value(cur, fields_out, nfields, true)?;
                if *nfields >= fields_out.len() {
                    return None;
                }
                fields_out[*nfields] = (key, val);
                *nfields += 1;
                cur.skip_ws();
                match cur.peek()? {
                    b',' => cur.pos += 1,
                    b'}' => {
                        cur.pos += 1;
                        return Some(BorrowedValue::Object(start, *nfields));
                    }
                    _ => return None,
                }
            }
        }
        _ => None,
    }
}

fn write_borrowed_value_fast(buf: &mut [u8], pos: &mut usize, value: BorrowedValue<'_>) -> bool {
    match value {
        BorrowedValue::Null => write_host_bytes(buf, pos, b"null"),
        BorrowedValue::Bool(flag) => {
            write_host_bytes(buf, pos, if flag { b"true" } else { b"false" })
        }
        BorrowedValue::Number(number) => write_host_number(buf, pos, number),
        BorrowedValue::Str(text) => write_host_text(buf, pos, text),
        BorrowedValue::Object(_, _) => false,
    }
}

/// The arguments a callback received, as host values read straight from their JSON, with no
/// `serde_json::Value` tree in between. The two shapes a call almost always has — no arguments and
/// a single `null` — are answered without reading any JSON at all. A malformed array is no
/// arguments.
fn parse_host_args(bytes: &[u8]) -> Vec<HostValue> {
    match bytes {
        b"[]" => Vec::new(),
        b"[null]" => vec![HostValue::Null],
        _ => match parse_host_args_fast(bytes) {
            Some(values) => values,
            None => serde_json::from_slice::<Vec<HostValue>>(bytes).unwrap_or_default(),
        },
    }
}

/// The deepest a fast host argument nests: the array Blood passes, plus three levels of objects.
/// Past it the bytes go to `serde_json`, whose reading is exact for every shape.
const HOST_FAST_DEPTH: u8 = 4;

/// Reads an argument array with no `serde_json` deserializer in the way: the shapes a host call
/// actually carries — primitives and plain objects of them — are read by walking the bytes once, and
/// an argument's `String` is built straight from the bytes it occupies.
///
/// Anything else answers `None` so `serde_json` reads it with exact fidelity: a decimal or an
/// exponent, an escape, a byte past ASCII, a control character, a nested array, a depth past
/// `HOST_FAST_DEPTH`, a number that does not fit in an `i64`, or any malformed syntax.
fn parse_host_args_fast(bytes: &[u8]) -> Option<Vec<HostValue>> {
    ArgsJson { bytes, pos: 0 }.arguments()
}

/// The fast argument reader's cursor over the bytes Blood passed.
struct ArgsJson<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl ArgsJson<'_> {
    /// The byte at the cursor, when the bytes hold one there.
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Steps past JSON's own whitespace: a space, a tab, a newline or a carriage return.
    fn skip_ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.pos += 1;
        }
    }

    /// Steps past `text` when it is what the cursor is on.
    fn literal(&mut self, text: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..self.pos + text.len())? != text {
            return None;
        }
        self.pos += text.len();
        Some(())
    }

    /// The argument values, from an array that is the whole of the bytes.
    fn arguments(&mut self) -> Option<Vec<HostValue>> {
        self.skip_ws();
        if self.peek()? != b'[' {
            return None;
        }
        self.pos += 1;
        // A host call almost always passes one argument, so the vector starts at room for it.
        let mut values = Vec::with_capacity(1);
        self.skip_ws();
        if self.peek()? == b']' {
            self.pos += 1;
        } else {
            loop {
                self.skip_ws();
                values.push(self.value(1)?);
                self.skip_ws();
                match self.peek()? {
                    b',' => self.pos += 1,
                    b']' => {
                        self.pos += 1;
                        break;
                    }
                    _ => return None,
                }
            }
        }
        self.skip_ws();
        (self.pos == self.bytes.len()).then_some(values)
    }

    /// One value, `depth` arrays and objects deep.
    fn value(&mut self, depth: u8) -> Option<HostValue> {
        match self.peek()? {
            b'n' => {
                self.literal(b"null")?;
                Some(HostValue::Null)
            }
            b't' => {
                self.literal(b"true")?;
                Some(HostValue::Bool(true))
            }
            b'f' => {
                self.literal(b"false")?;
                Some(HostValue::Bool(false))
            }
            b'"' => Some(HostValue::String(self.string()?)),
            b'{' => self.object(depth),
            b'-' | b'0'..=b'9' => Some(HostValue::Number(self.number()?)),
            // A nested array, and anything else, is a shape this reader leaves to `serde_json`.
            _ => None,
        }
    }

    /// A string of printable ASCII with nothing in it to escape. A quote, a backslash, a byte past
    /// ASCII and a control character all hand the string to `serde_json`, which decodes exactly what
    /// the program's own `JSON.parse` decodes.
    fn string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let start = self.pos;
        loop {
            let byte = self.peek()?;
            if byte == b'"' {
                // Every byte was checked to be printable ASCII, so the text is UTF-8 already.
                let text = std::str::from_utf8(self.bytes.get(start..self.pos)?).ok()?;
                self.pos += 1;
                return Some(text.to_owned());
            }
            if byte == b'\\' || !(0x20..0x80).contains(&byte) {
                return None;
            }
            self.pos += 1;
        }
    }

    /// An integer that fits in an `i64`, as the `f64` a host value carries it as. A fraction, an
    /// exponent, a leading zero and a negative zero are all `serde_json`'s, so every number keeps
    /// the exact value the deserializer gave it.
    fn number(&mut self) -> Option<f64> {
        let negative = self.peek()? == b'-';
        if negative {
            self.pos += 1;
        }
        let first = self.peek()?;
        if !first.is_ascii_digit() {
            return None;
        }
        if first == b'0' {
            // `-0` is the one integer whose sign a `f64` keeps, so it is not this path's to read.
            if negative {
                return None;
            }
            self.pos += 1;
            return Some(0.0);
        }
        let mut magnitude: u64 = 0;
        while let Some(byte @ b'0'..=b'9') = self.peek() {
            magnitude = magnitude
                .checked_mul(10)?
                .checked_add(u64::from(byte - b'0'))?;
            self.pos += 1;
        }
        let value = i64::try_from(magnitude).ok()?;
        Some(if negative { -value } else { value } as f64)
    }

    /// An object's fields, in the program's order, as many levels deep as `HOST_FAST_DEPTH` allows.
    /// The typed-array marker an object's one field may name is recognized exactly as the
    /// deserializer recognizes it.
    fn object(&mut self, depth: u8) -> Option<HostValue> {
        if depth >= HOST_FAST_DEPTH {
            return None;
        }
        self.pos += 1;
        let mut fields: Vec<(String, HostValue)> = Vec::with_capacity(2);
        self.skip_ws();
        if self.peek()? == b'}' {
            self.pos += 1;
            return Some(typed_or_object(fields));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.value(depth + 1)?;
            fields.push((key, value));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(typed_or_object(fields));
                }
                _ => return None,
            }
        }
    }
}

/// A namespace call's path: the dotted text Blood passes, or a JSON array of names. The text Blood
/// passes is UTF-8 already, so it is borrowed from the callback's bytes with no copy at all; text
/// that is not UTF-8 is converted lossily, and only a JSON array of names is joined afresh.
fn parse_path(bytes: &[u8]) -> Cow<'_, str> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => String::from_utf8_lossy(bytes),
    };
    if text.starts_with('[')
        && let Ok(Json::Array(items)) = serde_json::from_str::<Json>(&text)
    {
        let names: Vec<&str> = items.iter().filter_map(Json::as_str).collect();
        return Cow::Owned(names.join("."));
    }
    text
}

/// A path relative to the namespace's name: Blood may pass the name first (`tools.git.status`) or
/// only the path (`git.status`).
fn relative_path<'a>(name: &str, path: &'a str) -> &'a str {
    if path == name {
        return "";
    }
    match path.strip_prefix(name) {
        Some(rest) => match rest.strip_prefix('.') {
            Some(rest) => rest,
            None => path,
        },
        None => path,
    }
}

/// Computes a stable cache key for `ns_keys` (which has no `call_id` in the C ABI).
fn keys_cache_key(path: &[u8]) -> u64 {
    let mut h: u64 = FNV_OFFSET;
    for &b in path {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h | (1u64 << 63)
}

/// Returns and removes a cached oversized response when `key` matches and `out_len` is big enough.
/// An empty cache costs one atomic load and takes no lock, which is every call but a retry.
fn take_cached(cache: &AnswerCache, key: u64, out_len: usize) -> Option<Vec<u8>> {
    if !cache.non_empty.load(Ordering::Acquire) {
        return None;
    }
    let mut guard = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_key, bytes)) = guard.as_ref()
        && *cached_key == key
        && bytes.len() <= out_len
    {
        let taken = guard.take().map(|(_, b)| b);
        cache.non_empty.store(false, Ordering::Release);
        return taken;
    }
    None
}

/// Drops a cached answer, if the cache holds one. Like `take_cached`, an empty cache takes no lock.
fn clear_cached(cache: &AnswerCache) {
    if !cache.non_empty.load(Ordering::Acquire) {
        return;
    }
    let mut guard = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
    cache.non_empty.store(false, Ordering::Release);
}

/// Caches `bytes` as `key`'s answer, for Blood's retry with room for it.
fn store_cached(cache: &AnswerCache, key: u64, bytes: Vec<u8>) {
    let mut guard = cache.slot.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((key, bytes));
    cache.non_empty.store(true, Ordering::Release);
}

/// The output buffer Blood owns, as a `std::io::Write`: it fills the buffer in place and allocates
/// nothing. An answer bigger than the buffer sets `overflowed` and fails the write instead of
/// truncating, so the caller can size the answer and let Blood repeat the call with that room.
struct SliceWriter<'a> {
    buf: &'a mut [u8],
    written: usize,
    overflowed: bool,
}

impl<'a> SliceWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self {
            buf,
            written: 0,
            overflowed: false,
        }
    }
}

impl io::Write for SliceWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.write_all(data)?;
        Ok(data.len())
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        if data.len() > self.buf.len() - self.written {
            self.overflowed = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "the answer is bigger than the output buffer",
            ));
        }
        self.buf[self.written..self.written + data.len()].copy_from_slice(data);
        self.written += data.len();
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serializes `value` as JSON straight into `out`: no `serde_json::Value` tree, no intermediate
/// buffer, and when the answer fits, no allocation at all. An answer too big for `out` is cached
/// under `key` (when it can be) so Blood's retry with the room it asked for reads it instead of
/// running the host body twice.
fn write_cached_json_out<T>(out: &mut [u8], cache: &AnswerCache, key: u64, value: &T) -> i64
where
    T: Serialize + ?Sized,
{
    let out_len = out.len();
    let overflowed = {
        let mut writer = SliceWriter::new(out);
        if serde_json::to_writer(&mut writer, value).is_ok() {
            clear_cached(cache);
            return writer.written as i64;
        }
        writer.overflowed
    };
    // Either the answer is bigger than the buffer or the value could not be serialized at all:
    // writing it a second time sizes it, which is the length Blood needs to retry with, and tells
    // the two apart.
    let mut text: Vec<u8> = Vec::new();
    if overflowed {
        // The buffer was too small: starting the vector at the room it had keeps this one pass to a
        // single allocation, never asking for more than an answer the cache could keep.
        text.reserve(out_len.clamp(64, CACHE_MAX_BYTES));
    }
    if serde_json::to_writer(&mut text, value).is_err() {
        text.clear();
        text.extend_from_slice(b"null");
    }
    if overflowed && text.len() > out_len {
        let len = text.len() as i64;
        if text.len() <= CACHE_MAX_BYTES {
            store_cached(cache, key, text);
        } else {
            clear_cached(cache);
        }
        return len;
    }
    clear_cached(cache);
    write_out(out, &text, false)
}

/// The largest integer a `f64` still names exactly (`2^53 - 1`), which is the range a JSON number
/// can be written from without asking `serde_json` how many digits it would use.
const HOST_FAST_MAX_INT: f64 = 9_007_199_254_740_991.0;

/// Writes a host value into `out` as the JSON its `to_json` names. The shapes a host call almost
/// always answers with are written straight into the buffer, with no `serde_json` writer and no
/// allocation at all; anything else, an answer bigger than the buffer included, goes through
/// `write_cached_json_out`, which is exact for every value and caches what Blood retries for.
fn write_host_value_json_out(
    out: &mut [u8],
    cache: &AnswerCache,
    key: u64,
    value: &HostValue,
) -> i64 {
    let mut pos = 0usize;
    if write_host_value_fast(out, &mut pos, value, 0) {
        clear_cached(cache);
        return pos as i64;
    }
    write_cached_json_out(out, cache, key, value)
}

/// Writes `value`'s JSON at `pos` in `buf`, answering whether it wrote all of it. A value this does
/// not write exactly — a typed array, a non-finite or fractional number, a string with a byte to
/// escape, a nesting past `HOST_FAST_DEPTH`, or a write past the end of `buf` — answers `false`, and
/// what it wrote before that is the caller's to discard.
fn write_host_value_fast(buf: &mut [u8], pos: &mut usize, value: &HostValue, depth: u8) -> bool {
    match value {
        HostValue::Null => write_host_bytes(buf, pos, b"null"),
        HostValue::Bool(flag) => write_host_bytes(buf, pos, if *flag { b"true" } else { b"false" }),
        HostValue::Number(number) => write_host_number(buf, pos, *number),
        HostValue::String(text) => write_host_text(buf, pos, text),
        HostValue::Array(items) if depth < HOST_FAST_DEPTH => {
            if !write_host_bytes(buf, pos, b"[") {
                return false;
            }
            for (index, item) in items.iter().enumerate() {
                if index > 0 && !write_host_bytes(buf, pos, b",") {
                    return false;
                }
                if !write_host_value_fast(buf, pos, item, depth + 1) {
                    return false;
                }
            }
            write_host_bytes(buf, pos, b"]")
        }
        HostValue::Object(fields) if depth < HOST_FAST_DEPTH => {
            if !write_host_bytes(buf, pos, b"{") {
                return false;
            }
            for (index, (key, field)) in fields.iter().enumerate() {
                if index > 0 && !write_host_bytes(buf, pos, b",") {
                    return false;
                }
                if !write_host_text(buf, pos, key) || !write_host_bytes(buf, pos, b":") {
                    return false;
                }
                if !write_host_value_fast(buf, pos, field, depth + 1) {
                    return false;
                }
            }
            write_host_bytes(buf, pos, b"}")
        }
        _ => false,
    }
}

/// Appends `data` at `pos` in `buf` when it fits; a write past the end answers `false`.
fn write_host_bytes(buf: &mut [u8], pos: &mut usize, data: &[u8]) -> bool {
    let Some(room) = buf.len().checked_sub(*pos) else {
        return false;
    };
    if data.len() > room {
        return false;
    }
    buf[*pos..*pos + data.len()].copy_from_slice(data);
    *pos += data.len();
    true
}

/// Appends a string as JSON, when it is printable ASCII with nothing in it to escape: a quote, a
/// backslash, a control character and a byte past ASCII are `serde_json`'s to escape exactly.
fn write_host_text(buf: &mut [u8], pos: &mut usize, text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes
        .iter()
        .any(|&byte| !(0x20..0x7f).contains(&byte) || byte == b'"' || byte == b'\\')
    {
        return false;
    }
    write_host_bytes(buf, pos, b"\"")
        && write_host_bytes(buf, pos, bytes)
        && write_host_bytes(buf, pos, b"\"")
}

/// Appends a number as JSON, when it is an integer a `f64` names exactly: a fraction, an exponent, a
/// value past `2^53 - 1` and a negative zero all answer `false`.
fn write_host_number(buf: &mut [u8], pos: &mut usize, number: f64) -> bool {
    if !number.is_finite()
        || number.fract() != 0.0
        || !(-HOST_FAST_MAX_INT..=HOST_FAST_MAX_INT).contains(&number)
        // `-0` keeps its sign in a `f64` and `serde_json` writes it as `-0.0`, so it falls back.
        || (number == 0.0 && number.is_sign_negative())
    {
        return false;
    }
    write_host_int(buf, pos, number as i64)
}

/// Appends an integer as `serde_json` writes a whole `f64`: the sign, the digits, then `.0`.
fn write_host_int(buf: &mut [u8], pos: &mut usize, value: i64) -> bool {
    // Twenty digits and a sign cover every `i64`.
    let mut text = [0u8; 21];
    let mut start = text.len();
    let mut magnitude = value.unsigned_abs();
    loop {
        start -= 1;
        text[start] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        start -= 1;
        text[start] = b'-';
    }
    write_host_bytes(buf, pos, &text[start..])
}

/// Converts a caught Rust panic payload into a `PS_CB_ERR_GENERIC` error message in `out`.
fn write_host_panic(out: &mut [u8], payload: &(dyn std::any::Any + Send)) -> i64 {
    let detail = if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_owned()
    };
    let msg = format!("Host callback panicked: {detail}");
    write_out(out, msg.as_bytes(), true);
    ffi::PS_CB_ERR_GENERIC
}

/// Drives an async host future to completion, bounded by `timeout_ms` when set.
fn block_on_with_timeout<F: Future>(
    future: F,
    timeout_ms: Option<u64>,
) -> Result<F::Output, HostError> {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker: std::task::Waker = Arc::new(Unpark(std::thread::current())).into();
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    let deadline =
        timeout_ms.map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return Ok(value),
            Poll::Pending => match deadline {
                Some(dl) => {
                    let now = std::time::Instant::now();
                    if now >= dl {
                        return Err(HostError::new(
                            "TimeoutExceeded",
                            "Async host call timed out.",
                        ));
                    }
                    std::thread::park_timeout(dl.saturating_duration_since(now));
                }
                None => std::thread::park(),
            },
        }
    }
}

/// Writes a value's JSON into `out` in one pass, answers the whole length it needed.
#[allow(dead_code)]
fn write_json_out<T>(out: &mut [u8], value: &T) -> i64
where
    T: Serialize + ?Sized,
{
    let mut writer = SliceWriter::new(out);
    if serde_json::to_writer(&mut writer, value).is_ok() {
        return writer.written as i64;
    }
    let text = serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
    write_out(out, &text, false)
}

/// Copies `text` into `out`, answers the whole length it needed.
fn write_out(out: &mut [u8], text: &[u8], nul: bool) -> i64 {
    let room = if nul {
        out.len().saturating_sub(1)
    } else {
        out.len()
    };
    let count = text.len().min(room);
    out[..count].copy_from_slice(&text[..count]);
    if nul && !out.is_empty() {
        out[count] = 0;
    }
    text.len() as i64
}

/// Writes a host error as the callback convention names it.
fn write_host_error(out: &mut [u8], error: &HostError) -> i64 {
    let message = error.message.as_bytes();
    match error.kind.as_str() {
        "HostFailure" => {
            write_out(out, message, true);
            ffi::PS_CB_ERR_HOST
        }
        "NotFound" => {
            write_out(out, message, true);
            ffi::PS_CB_ERR_NOT_FOUND
        }
        "TypeError" => {
            write_out(out, message, true);
            ffi::PS_CB_ERR_TYPE
        }
        "RangeError" => {
            write_out(out, message, true);
            ffi::PS_CB_ERR_RANGE
        }
        "Error" => {
            write_out(out, message, true);
            ffi::PS_CB_ERR_GENERIC
        }
        kind => {
            let text = format!("{kind}\n{}", error.message);
            write_out(out, text.as_bytes(), true);
            ffi::PS_CB_ERR_CUSTOM
        }
    }
}

/// A borrowed slice of `len` bytes at `ptr`, empty when `len` is 0.
unsafe fn view<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 || ptr.is_null() {
        &[]
    } else {
        // SAFETY: the caller guarantees that `ptr` names `len` readable bytes for `'a`.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

/// A borrowed mutable slice of `len` bytes at `ptr`, empty when `len` is 0.
unsafe fn out_bytes<'a>(ptr: *mut u8, len: usize) -> &'a mut [u8] {
    if len == 0 || ptr.is_null() {
        &mut []
    } else {
        // SAFETY: the caller guarantees that `ptr` names `len` writable bytes for `'a`.
        unsafe { std::slice::from_raw_parts_mut(ptr, len) }
    }
}

/// Drives a host function's future to its end on this thread, parking until it is woken.
#[allow(dead_code)]
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker: std::task::Waker = Arc::new(Unpark(std::thread::current())).into();
    let mut context = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

/// The outcome envelope `runtime.blood` writes, read straight into the fields of a [`RawOutcome`]
/// and from there into an [`Outcome`].
fn parse_envelope(bytes: &[u8]) -> Result<Outcome, String> {
    if bytes.is_empty() {
        return Err("the runtime wrote no outcome".to_owned());
    }
    let raw: RawOutcome = serde_json::from_slice(bytes)
        .map_err(|error| format!("the outcome is not JSON: {error}"))?;
    Ok(raw.into_outcome())
}

/// The outcome envelope `runtime.blood` writes, as the fields it holds:
/// `{"ok":..,"value":..,"logs":[..],"warnings":[..],"truncated":..,"metadata":..}`, with the
/// failure's `kind`, `message`, `line` and `col` in place of `value`, and `suspended` and
/// `pending` when the run stopped on a durable host call.
///
/// Every field is optional here, so a field the envelope left out is the default it always had, and
/// reading the envelope into this shape keeps its bytes out of an intermediate
/// `serde_json::Value` tree: a log line is built once, and a value or a metadata object moves into
/// the outcome rather than being cloned out of a map.
#[derive(Deserialize)]
struct RawOutcome {
    /// Whether the run produced a value.
    ok: Option<bool>,
    /// The program's value, on success.
    value: Option<Json>,
    /// The failure's kind name: `"ParseError"`, `"StepExceeded"`, a host failure's kind, ...
    kind: Option<String>,
    /// The failure's message, which for a thrown error carries its stack.
    message: Option<String>,
    /// The 1-based line the failure happened on, or 0 when the runtime did not locate it.
    line: Option<u64>,
    /// The 1-based column the failure happened on, or 0 when the runtime did not locate it.
    col: Option<u64>,
    /// A nested error object, whose fields the failure is read from when the envelope carries one.
    error: Option<Json>,
    /// What the program logged, in order.
    logs: Option<Vec<LogText>>,
    /// The run's warnings, as the objects [`Diagnostic::from_json`] reads.
    warnings: Option<Vec<Json>>,
    /// Whether `max_output_bytes` cut logs or warnings.
    truncated: Option<bool>,
    /// The metadata the program set, or `null`.
    metadata: Option<Json>,
    /// Whether the run stopped on a durable host call.
    suspended: Option<bool>,
    /// The host call the run waits for while it is suspended.
    pending: Option<Json>,
}

impl RawOutcome {
    /// The outcome these fields name.
    fn into_outcome(self) -> Outcome {
        let RawOutcome {
            ok,
            value,
            kind,
            message,
            line,
            col,
            error,
            logs,
            warnings,
            truncated,
            metadata,
            suspended,
            pending,
        } = self;
        let result = if ok.unwrap_or(false) {
            Ok(value.unwrap_or(Json::Null))
        } else {
            Err(match error {
                Some(error) => Diagnostic::from_json(&error),
                None => Diagnostic::located(
                    kind.unwrap_or_else(|| "ExecutionFailure".to_owned()),
                    message.unwrap_or_default(),
                    line.unwrap_or(0),
                    col.unwrap_or(0),
                ),
            })
        };
        Outcome {
            result,
            logs: logs
                .unwrap_or_default()
                .into_iter()
                .filter_map(LogText::into_string)
                .collect(),
            warnings: warnings
                .unwrap_or_default()
                .iter()
                .map(Diagnostic::from_json)
                .collect(),
            truncated: truncated.unwrap_or(false),
            metadata: metadata.unwrap_or(Json::Null),
            suspended: suspended.unwrap_or(false),
            pending: pending.as_ref().and_then(parse_pending),
        }
    }
}

/// One log line of an outcome envelope: its text when it is a string, and nothing when it is
/// anything else, which the envelope's reader has always left out of the logs it reports.
struct LogText(Option<String>);

impl LogText {
    /// The line's text, when the envelope held a string.
    fn into_string(self) -> Option<String> {
        self.0
    }
}

impl<'de> Deserialize<'de> for LogText {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct LogVisitor;

        impl<'de> Visitor<'de> for LogVisitor {
            type Value = LogText;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a log line")
            }

            fn visit_str<E>(self, value: &str) -> Result<LogText, E> {
                Ok(LogText(Some(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<LogText, E> {
                Ok(LogText(Some(value)))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<LogText, D::Error>
            where
                D: Deserializer<'de>,
            {
                LogText::deserialize(deserializer)
            }

            fn visit_bool<E>(self, _: bool) -> Result<LogText, E> {
                Ok(LogText(None))
            }

            fn visit_i64<E>(self, _: i64) -> Result<LogText, E> {
                Ok(LogText(None))
            }

            fn visit_u64<E>(self, _: u64) -> Result<LogText, E> {
                Ok(LogText(None))
            }

            fn visit_f64<E>(self, _: f64) -> Result<LogText, E> {
                Ok(LogText(None))
            }

            fn visit_unit<E>(self) -> Result<LogText, E> {
                Ok(LogText(None))
            }

            fn visit_none<E>(self) -> Result<LogText, E> {
                Ok(LogText(None))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<LogText, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LogText(None))
            }

            fn visit_map<A>(self, mut map: A) -> Result<LogText, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LogText(None))
            }
        }

        deserializer.deserialize_any(LogVisitor)
    }
}

/// A `{"call_id":N,"path":"...","args":[...]}` pending call.
fn parse_pending(value: &Json) -> Option<PendingCall> {
    if value.is_null() {
        return None;
    }
    let object = value.as_object()?;
    Some(PendingCall {
        call_id: object.get("call_id").and_then(Json::as_u64)?,
        path: object
            .get("path")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned(),
        args: object.get("args").cloned().unwrap_or(Json::Null),
    })
}

/// A typed array's element kind's name.
fn elem_name(kind: u32) -> &'static str {
    match kind {
        ffi::ELEM_U8 => "Uint8Array",
        ffi::ELEM_U16 => "Uint16Array",
        ffi::ELEM_U32 => "Uint32Array",
        ffi::ELEM_I32 => "Int32Array",
        ffi::ELEM_F32 => "Float32Array",
        ffi::ELEM_F64 => "Float64Array",
        ffi::ELEM_ARRAY_BUFFER => "ArrayBuffer",
        ffi::ELEM_DATA_VIEW => "DataView",
        ffi::ELEM_I8 => "Int8Array",
        ffi::ELEM_U8C => "Uint8ClampedArray",
        ffi::ELEM_I16 => "Int16Array",
        ffi::ELEM_F16 => "Float16Array",
        ffi::ELEM_BIG_I64 => "BigInt64Array",
        ffi::ELEM_BIG_U64 => "BigUint64Array",
        _ => "Object",
    }
}

/// An element's width in bytes.
fn elem_width(kind: u32) -> usize {
    match kind {
        ffi::ELEM_U8 | ffi::ELEM_I8 | ffi::ELEM_U8C => 1,
        ffi::ELEM_U16 | ffi::ELEM_I16 | ffi::ELEM_F16 => 2,
        ffi::ELEM_U32 | ffi::ELEM_I32 | ffi::ELEM_F32 => 4,
        ffi::ELEM_F64 | ffi::ELEM_BIG_I64 | ffi::ELEM_BIG_U64 => 8,
        _ => 0,
    }
}

/// The element kind a name or a number names, when it names one.
fn elem_kind_of(value: &Json) -> Option<u32> {
    if let Some(number) = value.as_u64() {
        return u32::try_from(number)
            .ok()
            .filter(|kind| *kind <= ffi::ELEM_BIG_U64);
    }
    elem_kind_of_name(value.as_str()?)
}

/// The element kind a name names, when it names one.
fn elem_kind_of_name(name: &str) -> Option<u32> {
    let kind = match name {
        "Uint8Array" => ffi::ELEM_U8,
        "Uint16Array" => ffi::ELEM_U16,
        "Uint32Array" => ffi::ELEM_U32,
        "Int32Array" => ffi::ELEM_I32,
        "Float32Array" => ffi::ELEM_F32,
        "Float64Array" => ffi::ELEM_F64,
        "ArrayBuffer" => ffi::ELEM_ARRAY_BUFFER,
        "DataView" => ffi::ELEM_DATA_VIEW,
        "Int8Array" => ffi::ELEM_I8,
        "Uint8ClampedArray" => ffi::ELEM_U8C,
        "Int16Array" => ffi::ELEM_I16,
        "Float16Array" => ffi::ELEM_F16,
        "BigInt64Array" => ffi::ELEM_BIG_I64,
        "BigUint64Array" => ffi::ELEM_BIG_U64,
        _ => return None,
    };
    Some(kind)
}

/// A typed array a copy crosses as: `{"$typed": [<kind>, [<values>]]}` (or `"typed"`), as
/// `conformance/reference.rs`'s `describe` writes it.
fn typed_marker(map: &Map<String, Json>) -> Option<(u32, Vec<u8>)> {
    if map.len() != 1 {
        return None;
    }
    let (key, value) = map.iter().next()?;
    if key != "$typed" && key != "typed" {
        return None;
    }
    let pair = value.as_array()?;
    if pair.len() != 2 {
        return None;
    }
    let kind = elem_kind_of(&pair[0])?;
    let values = pair[1].as_array()?;
    let mut bytes = Vec::with_capacity(values.len() * elem_width(kind));
    for value in values {
        let number = value.as_f64()?;
        push_elem(&mut bytes, kind, number);
    }
    Some((kind, bytes))
}

/// A typed array as the numeric-keyed object its own `JSON.stringify` writes, or its byte list for
/// an ArrayBuffer and a DataView.
fn typed_json(kind: u32, bytes: &[u8]) -> Json {
    if kind == ffi::ELEM_ARRAY_BUFFER || kind == ffi::ELEM_DATA_VIEW {
        return Json::Array(bytes.iter().map(|byte| Json::from(*byte)).collect());
    }
    let width = elem_width(kind).max(1);
    let mut map = Map::new();
    let count = bytes.len() / width;
    for index in 0..count {
        let chunk = &bytes[index * width..(index + 1) * width];
        let number = read_elem(kind, chunk);
        map.insert(
            index.to_string(),
            match serde_json::Number::from_f64(number) {
                Some(number) => Json::Number(number),
                None => Json::Null,
            },
        );
    }
    Json::Object(map)
}

/// Reads one little-endian element.
fn read_elem(kind: u32, chunk: &[u8]) -> f64 {
    match kind {
        ffi::ELEM_F32 => f32::from_le_bytes(chunk.try_into().unwrap_or([0; 4])) as f64,
        ffi::ELEM_F64 => f64::from_le_bytes(chunk.try_into().unwrap_or([0; 8])),
        ffi::ELEM_I8 => chunk.first().map_or(0.0, |byte| *byte as i8 as f64),
        ffi::ELEM_U8 | ffi::ELEM_U8C => chunk.first().map_or(0.0, |byte| *byte as f64),
        ffi::ELEM_I16 => i16::from_le_bytes(chunk.try_into().unwrap_or([0; 2])) as f64,
        ffi::ELEM_U16 => u16::from_le_bytes(chunk.try_into().unwrap_or([0; 2])) as f64,
        ffi::ELEM_I32 => i32::from_le_bytes(chunk.try_into().unwrap_or([0; 4])) as f64,
        ffi::ELEM_U32 => u32::from_le_bytes(chunk.try_into().unwrap_or([0; 4])) as f64,
        _ => 0.0,
    }
}

/// Appends one little-endian element.
fn push_elem(bytes: &mut Vec<u8>, kind: u32, number: f64) {
    match kind {
        ffi::ELEM_F32 => bytes.extend_from_slice(&(number as f32).to_le_bytes()),
        ffi::ELEM_F64 => bytes.extend_from_slice(&number.to_le_bytes()),
        ffi::ELEM_I8 | ffi::ELEM_U8 | ffi::ELEM_U8C => bytes.push(number as i64 as u8),
        ffi::ELEM_I16 | ffi::ELEM_U16 | ffi::ELEM_F16 => {
            bytes.extend_from_slice(&(number as i64 as u16).to_le_bytes())
        }
        ffi::ELEM_I32 | ffi::ELEM_U32 => {
            bytes.extend_from_slice(&(number as i64 as u32).to_le_bytes())
        }
        ffi::ELEM_BIG_I64 | ffi::ELEM_BIG_U64 => {
            bytes.extend_from_slice(&(number as i64).to_le_bytes())
        }
        _ => {}
    }
}

/// A call's `PS_ERR_*` code, as an `Err`.
fn abi_result(code: i64) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(abi_message(code))
    }
}

/// What a `PS_ERR_*` code means.
fn abi_message(code: i64) -> String {
    match code {
        ffi::PS_ERR_HANDLE => "the runtime handle is invalid or closed".to_owned(),
        ffi::PS_ERR_BUSY => "the runtime is in use on another thread".to_owned(),
        ffi::PS_ERR_ARG => "an argument was refused".to_owned(),
        ffi::PS_ERR_STATE => "the runtime is not in a state this call allows".to_owned(),
        ffi::PS_ERR_OVERFLOW => "the output length does not fit in i64".to_owned(),
        ffi::PS_ERR_TRAP => last_trap_error()
            .unwrap_or_else(|| "a Blood runtime trap was caught at the C-ABI boundary".to_owned()),
        other => format!("the runtime answered {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_arguments_take_their_short_paths() {
        assert!(parse_host_args(b"[]").is_empty());
        assert_eq!(parse_host_args(b"[null]"), vec![HostValue::Null]);
        assert_eq!(
            parse_host_args(br#"[null,1,"two",{"k":null}]"#),
            vec![
                HostValue::Null,
                HostValue::Number(1.0),
                HostValue::String("two".to_owned()),
                HostValue::object([("k", HostValue::Null)]),
            ]
        );
        // A malformed array is no arguments, at either path.
        assert!(parse_host_args(b"[null").is_empty());
    }

    #[test]
    fn an_outcome_envelope_reads_every_field() {
        let outcome = parse_envelope(
            br#"{"ok":true,"value":{"a":[1,2]},"logs":["one",2],
                "warnings":[{"kind":"Deprecation","message":"old","line":3,"col":4}],
                "truncated":true,"metadata":{"m":1}}"#,
        )
        .expect("the envelope parses");
        assert_eq!(outcome.value(), Some(&json!({"a": [1, 2]})));
        assert_eq!(outcome.logs, vec!["one".to_owned()]);
        assert_eq!(
            outcome.warnings,
            vec![Diagnostic {
                kind: "Deprecation".to_owned(),
                message: "old".to_owned(),
                location: Some((3, 4)),
            }]
        );
        assert!(outcome.truncated);
        assert_eq!(outcome.metadata, json!({"m": 1}));
        assert!(!outcome.suspended);
        assert!(outcome.pending.is_none());
    }

    #[test]
    fn a_failure_envelope_keeps_its_diagnostic() {
        let outcome = parse_envelope(
            br#"{"ok":false,"kind":"ParseError","message":"bad","line":2,"col":7,
                "logs":[],"warnings":[],"truncated":false,"metadata":null}"#,
        )
        .expect("the envelope parses");
        let diagnostic = outcome.error().expect("the run failed");
        assert_eq!(diagnostic.kind, "ParseError");
        assert_eq!(diagnostic.message, "bad");
        assert_eq!(diagnostic.location, Some((2, 7)));
        assert_eq!(outcome.metadata, Json::Null);

        // A field the envelope leaves out is the default it always had.
        let outcome = parse_envelope(br#"{"ok":false}"#).expect("the envelope parses");
        let diagnostic = outcome.error().expect("the run failed");
        assert_eq!(diagnostic.kind, "ExecutionFailure");
        assert_eq!(diagnostic.message, "");
        assert_eq!(diagnostic.location, None);
        assert!(outcome.logs.is_empty());
        assert!(outcome.warnings.is_empty());
    }

    #[test]
    fn a_suspension_envelope_carries_its_pending_call() {
        let outcome = parse_envelope(
            br#"{"ok":true,"suspended":true,
                "pending":{"call_id":7,"path":"db.read","args":[1]},
                "logs":[],"warnings":[],"truncated":false,"metadata":null}"#,
        )
        .expect("the envelope parses");
        assert!(outcome.suspended);
        assert_eq!(outcome.value(), Some(&Json::Null));
        let pending = outcome.pending.expect("the run waits for a call");
        assert_eq!(pending.call_id, 7);
        assert_eq!(pending.path, "db.read");
        assert_eq!(pending.args, json!([1]));
    }
}
