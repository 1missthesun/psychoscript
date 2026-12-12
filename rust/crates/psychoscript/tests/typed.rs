//! Typed arrays and `ArrayBuffer`: their semantics (the programs of `tests/cases/typed-array-*.js` and the typed-array
//! bench programs), the heap cap, and the host's zero-copy access to their bytes (`HostValue::TypedArray`).

#![cfg(feature = "compiler")]

use std::sync::{Arc, Mutex};

use psychoscript::{
    Data, DiagnosticKind, DurableFunction, HostFunction, HostValue, Limits, Runtime, TypedArray,
    TypedKind,
};
use serde_json::json;

#[path = "../../../conformance/reference.rs"]
mod reference;
mod support;

fn value(rt: &Runtime, code: &str) -> psychoscript::Json {
    match rt.execute(code).result {
        Ok(v) => v.to_json(),
        Err(d) => panic!("{code}: {}", d.message_lossy()),
    }
}

/// The programs `tests/cases/typed-array-*.js` and `bench/typed/*.js`, with typed arrays and the `tools` namespace of
/// `conformance/reference.rs` (`tools.upload` sums the bytes it borrows), some under a heap cap: what each returns or
/// how it fails, and what it logs.
#[test]
fn programs() {
    let runtime = |cap: Option<u64>| {
        Runtime::make()
            .globals(|_| [("tools", HostValue::from(reference::tools()))])
            .limits(Limits {
                max_heap_bytes: cap,
                ..Limits::default()
            })
    };
    macro_rules! case {
        ($path:literal, $cap:expr, $expected:expr, $logs:expr) => {
            support::check(&runtime($cap), $path, include_str!($path), $expected, $logs)
        };
    }
    case!(
        "cases/typed-array-construct.js",
        None,
        Ok(json!([
            [
                ["Uint8Array", 1, 1, 3, 3],
                ["Uint16Array", 2, 2, 6, 3],
                ["Uint32Array", 4, 4, 12, 3],
                ["Int32Array", 4, 4, 12, 3],
                ["Float32Array", 4, 4, 12, 3],
                ["Float64Array", 8, 8, 24, 3]
            ],
            [1, 2, 3],
            [4, 5],
            [4, 0, 16],
            [3, 4, 6],
            [1, 8],
            [10.333333015441895, 11.666666984558105, 13],
            [1, 2, 1],
            [0, 0, 0],
            [16, 1, 2, 0]
        ])),
        &[]
    );
    case!(
        "cases/typed-array-convert.js",
        None,
        Ok(json!([
            [
                "1.100000023841858",
                "16777216",
                "Infinity",
                "-0.10000000149011612",
                "0",
                "2.5"
            ],
            [3, 65535, 1, 0, 0, 65535],
            [4294967295u32, 5, 3, 4294967293u32, 0],
            [-2147483648, 2147483647, -3, -1, 12],
            ["0.1", "0.3333333333333333", "0", "Infinity"],
            [44, 255, 1, 255],
            [1.100000023841858, 2.200000047683716],
            true
        ])),
        &[]
    );
    case!(
        "cases/typed-array-errors.js",
        None,
        Ok(json!([
            [
                "RangeError: start offset of Float32Array should be a multiple of 4",
                "RangeError: byte length of Float32Array should be a multiple of 4",
                "RangeError: Start offset 20 is outside the bounds of the buffer",
                "RangeError: Start offset -4 is outside the bounds of the buffer",
                "RangeError: Invalid typed array length: 10",
                "RangeError: Invalid typed array length: -1",
                "RangeError: Invalid typed array length: -1",
                "ok",
                "ok",
                "TypeError: Constructor Float32Array requires 'new'.",
                "TypeError: Constructor ArrayBuffer requires 'new'.",
                "RangeError: Float32Array.set: the source does not fit at that offset.",
                "RangeError: Float32Array.set: the source does not fit at that offset.",
                "RangeError: Invalid array buffer length",
                "TypeError: Float32Array.prototype.at called on incompatible receiver an array.",
                "TypeError: Float32Array.prototype.at called on incompatible receiver an ArrayBuffer.",
                "TypeError: ArrayBuffer.prototype.slice called on incompatible receiver a Float32Array.",
                "TypeError: Uint8Array.prototype.toHex called on incompatible receiver a Float32Array.",
                "TypeError: Cannot set property 'length' of a Float32Array which has only a getter.",
                "TypeError: Cannot set property 'buffer' of a Float32Array which has only a getter.",
                "TypeError: TypedArray.map expects a function callback.",
                "TypeError: %TypedArray%.prototype.forEach called on incompatible receiver an ArrayBuffer.",
                "TypeError: crypto.getRandomValues expects an integer typed array, received a Float32Array.",
                "TypeError: Float32Array.from expects a function callback.",
                "ok",
                "TypeError: Cannot delete property '0'.",
                "TypeError: Accessor properties are not supported on array elements; store the value or use a plain object."
            ],
            null,
            4
        ])),
        &[]
    );
    case!(
        "cases/typed-array-from-like.js",
        None,
        Ok(json!([
            [1.5, null],
            [4],
            [0, 0],
            [],
            [
                "TypeError",
                "Uint32Array.from expects a Uint8Array, an array, an iterable, or an array-like of numbers, received null."
            ],
            [],
            ["RangeError", "Invalid typed array length: -1"],
            [16, 4, 2]
        ])),
        &[]
    );
    // 64 bytes for the Float32Array, 4000 for its buffer, and 64 for the subarray, which shares the buffer.
    case!(
        "cases/typed-array-heap-over.js",
        Some(4_127),
        Err(DiagnosticKind::MemoryLimitExceeded),
        &[]
    );
    case!(
        "cases/typed-array-heap-under.js",
        Some(4_128),
        Ok(json!(1000)),
        &[]
    );
    case!(
        "cases/typed-array-index.js",
        None,
        Ok(json!([
            [1.5, 2.25, 1, null, null, null, 1.5, 1, null, 7, 0, null],
            204.75,
            2,
            ["0", "1", "2"],
            3
        ])),
        &[]
    );
    let shared = concat!(
        "constructor,BYTES_PER_ELEMENT,length,byteLength,byteOffset,buffer,at,slice,subarray,set,fill,reverse,sort,",
        "toSorted,toReversed,with,copyWithin,indexOf,lastIndexOf,includes,join,toString,keys,values,entries,map,filter,",
        "forEach,some,every,find,findIndex,findLast,findLastIndex,reduce,reduceRight"
    );
    let statics = "length,name,prototype,from,of,BYTES_PER_ELEMENT";
    case!(
        "cases/typed-array-keys.js",
        None,
        Ok(json!({
            "ArrayBuffer": "length,name,prototype,isView",
            "ArrayBuffer.prototype": "constructor,byteLength,slice",
            "Uint8Array": "length,name,prototype,from,of,fromBase64,fromHex,BYTES_PER_ELEMENT",
            "Uint8Array.prototype": "constructor,BYTES_PER_ELEMENT,length,byteLength,byteOffset,buffer,at,slice,subarray,set,fill,reverse,sort,toSorted,toReversed,with,copyWithin,indexOf,lastIndexOf,includes,join,toString,toBase64,toHex,setFromBase64,setFromHex,keys,values,entries,map,filter,forEach,some,every,find,findIndex,findLast,findLastIndex,reduce,reduceRight",
            "Uint16Array": statics,
            "Uint16Array.prototype": shared,
            "Uint32Array": statics,
            "Uint32Array.prototype": shared,
            "Int32Array": statics,
            "Int32Array.prototype": shared,
            "Float32Array": statics,
            "Float32Array.prototype": shared,
            "Float64Array": statics,
            "Float64Array.prototype": shared
        })),
        &[]
    );
    case!(
        "cases/typed-array-methods.js",
        None,
        Ok(json!([
            [4, 0.10000000149011612, 7, 8],
            [4, 0.5, 0.5, 8],
            1,
            2,
            1,
            true,
            -1,
            false,
            8,
            null,
            null,
            null,
            0.5,
            4,
            4,
            ["0", "1", "2", "3"],
            false,
            true,
            "4|0.5|0.5|8",
            "4,0.5,0.5,8",
            "1,-2",
            "4,0.5,0.5,8",
            [0, 1, 2, 3],
            [[0, 4], [1, 0.5], [2, 0.5], [3, 8]],
            [4, 0.5, 0.5, 8],
            [3, 2, 1],
            [9, 9],
            true,
            -1,
            6,
            11,
            9,
            [2, 4],
            "{\"0\":1.5,\"1\":2}",
            "{\"b\":{}}",
            "[object Float32Array]",
            "[object ArrayBuffer]",
            "object",
            false,
            true,
            true,
            false,
            true,
            "Float32Array",
            true
        ])),
        &[
            "Float32Array(2) [1.5,-2] Uint16Array(2) [0,0] ArrayBuffer { byteLength: 3 }",
            "[object ArrayBuffer]"
        ]
    );
    // A typed array cannot be a program's result: it asks for its values instead.
    case!(
        "cases/typed-array-result.js",
        None,
        Err(DiagnosticKind::InvalidDataValue),
        &[]
    );
    case!(
        "cases/typed-array-views.js",
        None,
        Ok(json!([
            [0, 0, 128, 63],
            true,
            true,
            2,
            2,
            4,
            true,
            8,
            2,
            false,
            0,
            8,
            7,
            true,
            16,
            257,
            2147483649u32,
            "0,0,0,64",
            false,
            4,
            0,
            true,
            false,
            false,
            false
        ])),
        &[]
    );
    case!(
        "../../../bench/typed/bench-host-bytes.js",
        None,
        Ok(json!(989211)),
        &[]
    );
    case!(
        "../../../bench/typed/bench-typed-fill.js",
        None,
        Ok(json!(25004250000u64)),
        &[]
    );
    case!(
        "../../../bench/typed/bench-typed-matrix.js",
        None,
        Ok(json!(-2500)),
        &[]
    );
    case!(
        "cases/typed-array-kinds.js",
        None,
        Ok(json!([
            [
                "127,127",
                "0,255",
                "-25536,-1",
                "0.0999755859375,0.0999755859375",
                "778448486",
                "18446634401702903679,778448486"
            ],
            "NaN,NaN",
            "18446634401702903679,18446744073709551615",
            true,
            ["bigint"],
            "1,18446744073709551615",
            "255,0"
        ])),
        &[]
    );
    case!(
        "cases/typed-array-callbacks.js",
        None,
        Ok(json!([
            [
                "-15532,-19995,24470,10007",
                "15,255,45",
                "6,-14,4",
                "3,2",
                true,
                2,
                1,
                -1,
                true,
                true,
                "-2",
                "r,1,9,-2,5",
                ":5:7:9:1",
                "-1,0,0,0.5,3,NaN",
                true,
                "0,0,0.5,NaN,-1,3",
                "3,-1,NaN,0.5,0,0",
                "9,7,5,1",
                "-7,2,3",
                "10,200,255",
                "1,2,3",
                "4,5,3,4,5",
                "1,9,3",
                "0,3,5,1,9",
                10,
                999500,
                999.5,
                true,
                "h\u{e9}llo"
            ],
            [
                "TypeError: TypedArray.reduce of an empty array with no initial value.",
                "TypeError: Cannot convert a number to a BigInt.",
                "RangeError: Invalid typed array index",
                "TypeError: TypedArray.sort expects a function callback.",
                "TypeError: %TypedArray%.prototype.toSorted called on incompatible receiver an array."
            ]
        ])),
        &[]
    );
    case!(
        "../../../bench/typed/bench-vertex-transform.js",
        None,
        Ok(json!(81.15693980455399)),
        &[]
    );
}

#[test]
fn programs_in_the_round_trip_mode() {
    support::in_round_trip_mode("programs");
}

#[test]
fn elements_round_and_wrap_and_views_share_their_buffer() {
    let rt = Runtime::make();
    assert_eq!(
        value(
            &rt,
            "const f = new Float32Array(2); f[0] = 1.1; f[1] = 16777217; \
             const u = new Uint16Array([-1, 65537]); const i = new Int32Array([2 ** 31]); \
             return [f[0], f[1], u[0], u[1], i[0], new Uint32Array([-1])[0]]"
        ),
        json!([
            1.100000023841858,
            16777216,
            65535,
            1,
            -2147483648,
            4294967295u32
        ])
    );
    assert_eq!(
        value(
            &rt,
            "const b = new ArrayBuffer(8); const f = new Float32Array(b); const u = new Uint8Array(b, 4); \
             f[1] = 1; const s = f.subarray(1); s[0] = 2; \
             return [Array.from(u), f[1], s.buffer === b, f.buffer === b, f[2], f[-1], f.length, s.byteOffset]"
        ),
        json!([[0, 0, 0, 64], 2, true, true, null, null, 2, 4])
    );
}

#[test]
fn storage_counts_against_the_heap_cap_once_per_buffer() {
    let capped = |bytes| {
        Runtime::make().limits(Limits {
            max_heap_bytes: Some(bytes),
            ..Limits::default()
        })
    };
    // 64 for the Float32Array, 4000 for its buffer, and 64 for the view that shares it.
    let code = "Math.kept = new Float32Array(1000); Math.view = Math.kept.subarray(10); return 1";
    assert!(capped(4128).execute(code).result.is_ok());
    let error = capped(4127).execute(code).result.unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::MemoryLimitExceeded);
    // A growing set of buffers stops the run; buffers that become garbage don't count.
    let grow = "const kept = []; while (true) kept.push(new Float64Array(1000))";
    assert_eq!(
        capped(1_000_000).execute(grow).result.unwrap_err().kind,
        DiagnosticKind::MemoryLimitExceeded
    );
    let churn = "let s = 0; for (let i = 0; i < 2000; i++) { const f = new Float64Array(1000); f[0] = i; s += f[0] } return s";
    assert_eq!(value(&capped(1_000_000), churn), json!(1999000));
}

type Kept = Arc<Mutex<Vec<TypedArray>>>;

/// A runtime whose `upload(...views)` sums the bytes of each view it borrows and keeps the handles, `scale(view, k)`
/// multiplies each element in place, `later(view)` is async and keeps its handle, `mesh()` returns a Float32Array of
/// bytes the host made and keeps a handle on it, `echo(view)` returns the handle it got, and `stale()` returns the
/// handle kept first.
fn gpu() -> (Runtime, Kept) {
    let kept: Kept = Arc::default();
    let k = kept.clone();
    let rt = Runtime::make().globals(move |_| {
        let (upload, later, mesh, stale) = (k.clone(), k.clone(), k.clone(), k.clone());
        [
            (
                "upload",
                HostFunction::new(move |args, _| {
                    let mut sum = 0u64;
                    for a in &args {
                        let HostValue::TypedArray(t) = a else {
                            panic!("expected a typed array, got {a:?}")
                        };
                        upload.lock().unwrap().push(t.clone());
                        sum += t.with_bytes(|b| b.iter().map(|x| *x as u64).sum::<u64>());
                    }
                    HostValue::Number(sum as f64)
                }),
            ),
            (
                "scale",
                HostFunction::new(|args, _| {
                    let HostValue::TypedArray(t) = &args[0] else {
                        panic!("expected a typed array")
                    };
                    let k = args[1].as_f64().unwrap_or(1.0);
                    let kind = t.kind();
                    t.with_bytes_mut(|b| {
                        for c in b.chunks_exact_mut(kind.size()) {
                            let v = kind.read(c);
                            kind.write(v * k, c);
                        }
                    });
                    HostValue::Undefined
                }),
            ),
            (
                "later",
                HostFunction::new_async(move |args, _| {
                    let HostValue::TypedArray(t) = args[0].clone() else {
                        panic!("expected a typed array")
                    };
                    later.lock().unwrap().push(t.clone());
                    async move {
                        t.with_bytes_mut(|b| b.fill(0));
                        Ok(HostValue::Number(t.byte_len() as f64))
                    }
                }),
            ),
            (
                "mesh",
                HostFunction::new(move |_, _| {
                    let t = TypedArray::from_f32(&[1.0, 2.0, 3.0]);
                    mesh.lock().unwrap().push(t.clone());
                    HostValue::TypedArray(t)
                }),
            ),
            ("echo", HostFunction::new(|args, _| args[0].clone())),
            (
                "stale",
                HostFunction::new(move |_, _| {
                    HostValue::TypedArray(stale.lock().unwrap()[0].clone())
                }),
            ),
        ]
    });
    (rt, kept)
}

#[test]
fn a_synchronous_host_function_borrows_the_bytes_for_the_call() {
    let (rt, kept) = gpu();
    let v = value(
        &rt,
        "const f = new Float32Array([1, 2, 3, 4]); const sum = upload(f.subarray(1, 3)); \
         scale(f, 10); return [sum, Array.from(f)]",
    );
    // The bytes of 2 and 3 as float32: 0,0,0,64 and 0,0,64,64.
    assert_eq!(v, json!([64 + 128, [10, 20, 30, 40]]));
    let kept = kept.lock().unwrap();
    let view = &kept[0];
    assert_eq!(
        (view.kind(), view.len(), view.byte_len()),
        (TypedKind::F32, 2, 8)
    );
    // Once the call returned, the bytes are the program's again: the handle is empty.
    assert!(view.to_vec().is_empty());
}

#[test]
fn views_of_one_buffer_in_one_call_borrow_it_together() {
    let (rt, kept) = gpu();
    // The ArrayBuffer and two views of it, in the same call: each sees the bytes.
    let v = value(
        &rt,
        "const b = new ArrayBuffer(8); const f = new Float32Array(b); f[0] = 2; f[1] = 2; \
         return upload(b, new Int32Array(b, 4), f)",
    );
    // 2 as float32 is 0,0,0,64: 128 for the buffer, 64 for the Int32Array of its second half, 128 for the Float32Array.
    assert_eq!(v, json!(128 + 64 + 128));
    let kinds: Vec<TypedKind> = kept.lock().unwrap().iter().map(TypedArray::kind).collect();
    assert_eq!(
        kinds,
        vec![TypedKind::ArrayBuffer, TypedKind::I32, TypedKind::F32]
    );
}

#[test]
fn a_dataview_is_lent_like_the_other_views() {
    let (rt, kept) = gpu();
    // Its bytes in place, part of its buffer; what the host returns of it is a DataView of the same buffer.
    let v = value(
        &rt,
        "const b = new ArrayBuffer(8); const d = new DataView(b, 2, 4); d.setUint8(0, 3); d.setUint8(3, 4); \
         const r = echo(d); r.setUint8(1, 9); \
         return [upload(d), r instanceof DataView, r.buffer === b, r.byteOffset, Array.from(new Uint8Array(b))]",
    );
    assert_eq!(v, json!([16, true, true, 2, [0, 0, 3, 9, 0, 4, 0, 0]]));
    let kept = kept.lock().unwrap();
    assert_eq!(
        (kept[0].kind(), kept[0].len(), kept[0].byte_len()),
        (TypedKind::DataView, 4, 4)
    );
}

/// Int8Array, Uint8ClampedArray, Int16Array, Float16Array, BigInt64Array and BigUint64Array, as the reference's
/// typed arrays (#152) convert, share and refuse their elements: the expected result is what it gives.
#[test]
fn the_other_standard_kinds_convert_as_the_reference_does() {
    let rt = Runtime::make();
    let v = value(
        &rt,
        r#"const out = []
const nums = [1.5, 2.5, -1, 300, -300, NaN, 65520, 1e-8]
for (const K of [Int8Array, Uint8ClampedArray, Int16Array, Float16Array]) {
  out.push([K.name, K.BYTES_PER_ELEMENT, Array.from(K.from(nums)), String(new K(new ArrayBuffer(8), 2, 2).byteOffset)])
}
const big = (K) => { const a = new K(3); a[0] = -1n; a[1] = 2n ** 64n + 5n; a[2] = "7"; return [K.name, [...a].map(String), a.indexOf(5n), a.includes(7n)] }
out.push(big(BigInt64Array), big(BigUint64Array))
const errors = [() => { new BigInt64Array(1)[0] = 1 }, () => new BigInt64Array(new Int8Array(1)), () => new Int16Array(new BigUint64Array(1))]
out.push(errors.map((f) => { try { f() } catch (e) { return e.name + ": " + e.message } }))
const buf = new ArrayBuffer(8)
new Int8Array(buf)[0] = -1
new Uint8ClampedArray(buf)[1] = 999
new Float16Array(buf)[1] = 1.5
out.push(Array.from(new Uint8Array(buf)), String(new BigInt64Array(buf)), ArrayBuffer.isView(new Float16Array(1)), Object.prototype.toString.call(new BigUint64Array(1)))
return out"#,
    );
    assert_eq!(
        v,
        json!([
            ["Int8Array", 1, [1, 2, -1, 44, -44, 0, -16, 0], "2"],
            ["Uint8ClampedArray", 1, [2, 2, 0, 255, 0, 0, 255, 0], "2"],
            ["Int16Array", 2, [1, 2, -1, 300, -300, 0, -16, 0], "2"],
            [
                "Float16Array",
                2,
                [1.5, 2.5, -1, 300, -300, null, null, 0],
                "2"
            ],
            ["BigInt64Array", ["-1", "5", "7"], 1, true],
            [
                "BigUint64Array",
                ["18446744073709551615", "5", "7"],
                1,
                true
            ],
            [
                "TypeError: Cannot convert a number to a BigInt.",
                "TypeError: Cannot mix BigInt and other types, use explicit conversions",
                "TypeError: Cannot mix BigInt and other types, use explicit conversions"
            ],
            [255, 255, 0, 62, 0, 0, 0, 0],
            "1040252927",
            true,
            "[object BigUint64Array]"
        ])
    );
}

#[test]
fn the_other_kinds_are_lent_with_their_kind() {
    let (rt, kept) = gpu();
    let v = value(
        &rt,
        "return upload(new BigInt64Array([-1n]), new Float16Array([1]), new Uint8ClampedArray([300]))",
    );
    assert_eq!(v, json!(255 * 8 + 60 + 255));
    let kinds: Vec<TypedKind> = kept.lock().unwrap().iter().map(TypedArray::kind).collect();
    assert_eq!(
        kinds,
        vec![TypedKind::BigI64, TypedKind::F16, TypedKind::U8C]
    );
}

#[test]
fn an_async_host_function_gets_a_copy() {
    let (rt, kept) = gpu();
    let v = value(
        &rt,
        "const f = new Float32Array([1, 2]); const n = await later(f); return [n, Array.from(f)]",
    );
    // Its write went to its copy, which it keeps.
    assert_eq!(v, json!([8, [1, 2]]));
    assert_eq!(kept.lock().unwrap()[0].values(), vec![0.0, 0.0]);
}

#[test]
fn a_returned_typed_array_is_the_program_s() {
    let (rt, kept) = gpu();
    // Bytes the host made become the program's: the host's handle is empty after the call.
    let v = value(
        &rt,
        "const m = mesh(); m[1] = 7; return [m.constructor.name, Array.from(m), m.byteLength, m.buffer.byteLength]",
    );
    assert_eq!(v, json!(["Float32Array", [1, 7, 3], 12, 12]));
    assert!(kept.lock().unwrap()[0].to_vec().is_empty());
    // A handle the call got is the program's buffer again.
    let v = value(
        &rt,
        "const f = new Float32Array([1, 2, 3]); const r = echo(f.subarray(1)); r[0] = 9; \
         return [r === f, r.buffer === f.buffer, Array.from(f), r.length]",
    );
    assert_eq!(v, json!([false, true, [1, 9, 3], 2]));
    // One kept past its call has no bytes left to give.
    let o = rt.execute("stale()");
    let error = o.result.unwrap_err();
    assert!(
        error.message_lossy().contains("whose bytes are gone"),
        "{}",
        error.message_lossy()
    );
    assert!(TypedArray::new(TypedKind::U16, vec![1, 0, 2]).is_none());
}

#[test]
fn a_uint8array_crosses_as_a_copy() {
    let seen: Arc<Mutex<Option<HostValue>>> = Arc::default();
    let s = seen.clone();
    let rt = Runtime::make().globals(move |_| {
        let s = s.clone();
        [(
            "take",
            HostFunction::new(move |args, _| {
                *s.lock().unwrap() = args.into_iter().next();
                HostValue::Undefined
            }),
        )]
    });
    value(&rt, "take(new Uint8Array([1, 2])); return 1");
    assert!(matches!(&*seen.lock().unwrap(), Some(HostValue::Bytes(b)) if b == &[1, 2]));
}

#[test]
fn every_runtime_has_them_and_host_functions_return_them_as_views() {
    let rt = Runtime::make().globals(|_| {
        [
            (
                "wide",
                HostFunction::new(|_, _| {
                    HostValue::TypedArray(TypedArray::new(TypedKind::U16, vec![7, 0]).unwrap())
                }),
            ),
            (
                "nested",
                HostFunction::new(|_, _| {
                    let i = TypedArray::new(TypedKind::I32, vec![0; 4]).unwrap();
                    HostValue::object([("list", HostValue::array([HostValue::TypedArray(i)]))])
                }),
            ),
            (
                "buf",
                HostFunction::new(|_, _| {
                    HostValue::TypedArray(
                        TypedArray::new(TypedKind::ArrayBuffer, vec![5, 6]).unwrap(),
                    )
                }),
            ),
        ]
    });
    let names = [
        "ArrayBuffer",
        "Uint16Array",
        "Uint32Array",
        "Int32Array",
        "Float32Array",
        "Float64Array",
    ];
    let types = names.map(|n| format!("typeof {n}")).join(", ");
    assert_eq!(
        value(&rt, &format!("return [{types}, typeof Uint8Array]")),
        json!(vec!["function"; 7])
    );
    assert!(
        names
            .iter()
            .all(|n| psychoscript::global_names().contains(n))
    );
    // A built-in global, which a program cannot assign to.
    let e = rt.execute("Float32Array = 1").result.unwrap_err();
    assert_eq!(
        e.message_lossy(),
        "TypeError: Cannot assign to constant 'Float32Array'.\n    at <program>:1:1"
    );
    assert_eq!(
        value(
            &rt,
            "const w = wide(); return [w.constructor.name, Array.from(w), nested().list[0] instanceof Int32Array]"
        ),
        json!(["Uint16Array", [7], true])
    );
    assert_eq!(
        value(
            &rt,
            "const b = buf(); return [b instanceof ArrayBuffer, b.byteLength, Array.from(new Uint8Array(b))]"
        ),
        json!([true, 2, [5, 6]])
    );
    // A Uint8Array is a typed array too: a view of an ArrayBuffer, with no element at a key such as -1 or 1.5.
    assert_eq!(
        value(
            &rt,
            "const u = new Uint8Array(2); u[-1] = 5; u[1.5] = 6; \
             return [u.byteLength, u.byteOffset, u.buffer instanceof ArrayBuffer, u.buffer.byteLength, Object.keys(u), u[-1], 'byteLength' in u]"
        ),
        json!([2, 0, true, 2, ["0", "1"], null, true])
    );
}

#[test]
fn async_and_durable_host_functions_get_copies() {
    let kept: Kept = Arc::default();
    let (a, d) = (kept.clone(), kept.clone());
    let rt = Runtime::make().globals(move |_| {
        let (a, d) = (a.clone(), d.clone());
        // Each keeps its handle and writes 7 into the first element.
        let take = move |kept: &Kept, arg: &HostValue| {
            let HostValue::TypedArray(t) = arg.clone() else {
                panic!("expected a typed array")
            };
            kept.lock().unwrap().push(t.clone());
            t
        };
        vec![
            (
                "send".to_owned(),
                HostValue::from(HostFunction::new_async(move |args, _| {
                    let t = take(&a, &args[0]);
                    async move {
                        t.with_bytes_mut(|b| TypedKind::F32.write(7.0, &mut b[..4]));
                        Ok(HostValue::Undefined)
                    }
                })),
            ),
            (
                "job".to_owned(),
                HostValue::from(DurableFunction::new(
                    move |args, _| {
                        let t = take(&d, &args[0]);
                        t.with_bytes_mut(|b| TypedKind::I32.write(7.0, &mut b[..4]));
                        async { Ok(Data::Null) }
                    },
                    |_, _| async { Ok(HostValue::Undefined) },
                    |_, _| async {},
                )),
            ),
        ]
    });
    let v = value(
        &rt,
        "const f = new Float32Array([1, 2]); const g = new Int32Array([3, 4]); \
         const p = send(f); const q = job(g); f[1] = 9; g[1] = 9; await p; await q; \
         return [Array.from(f), Array.from(g)]",
    );
    // The host's writes went to its copies, and the program's writes after the calls didn't reach them.
    assert_eq!(v, json!([[1, 9], [3, 9]]));
    let kept = kept.lock().unwrap();
    assert_eq!(kept[0].values(), vec![7.0, 2.0]);
    assert_eq!(kept[1].values(), vec![7.0, 4.0]);
}

/// The typed arrays besides Uint8Array are a lazy group of built-ins: a run that doesn't name them, reach a typed
/// array's `buffer` or get one from the host doesn't make them, whatever else it uses.
#[test]
fn a_run_that_does_not_use_them_does_not_make_them() {
    let objects = |code: &str| -> u64 {
        let slot: Arc<Mutex<Option<psychoscript::Run>>> = Arc::default();
        let s = slot.clone();
        let rt = Runtime::make().globals(move |run| {
            *s.lock().unwrap() = Some(run.clone());
            [
                (
                    "bytes",
                    HostFunction::new(|_, _| HostValue::Bytes(vec![1, 2])),
                ),
                (
                    "floats",
                    HostFunction::new(|_, _| HostValue::TypedArray(TypedArray::from_f32(&[1.0]))),
                ),
            ]
        });
        if let Err(d) = rt.execute(code).result {
            panic!("{code}: {}", d.message_lossy());
        }
        let run = slot.lock().unwrap().clone().unwrap();
        run.heap_stats().objects
    };
    let group = objects("Float32Array; return 1") - objects("return 1");
    assert!(group > 50, "{group}");
    for code in [
        "return 1",
        "return typeof Map",
        "return [1].constructor.name",
        "return JSON.stringify({ a: [1], d: new Date(0) })",
        "return structuredClone({ a: [1] }).a.length",
        "return crypto.randomUUID().length",
        "return new Uint8Array([1, 2]).subarray(1).byteLength",
        "return Buffer.from('x').toString('hex')",
        "return new TextDecoder().decode(new TextEncoder().encode('x'))",
        "return atob(btoa('x'))",
        "return bytes().length",
    ] {
        assert_eq!(
            objects(&format!("Float32Array; {code}")) - objects(code),
            group,
            "{code}"
        );
    }
    // A typed array's `buffer` and a host function's Float32Array make them on the way.
    let reached = objects("return new Uint8Array(1).buffer.byteLength")
        - objects("return new Uint8Array(1).byteLength");
    assert!(reached > group, "{reached}");
    assert_eq!(
        objects("Float32Array; return floats().length"),
        objects("return floats().length")
    );
}

/// A run that made them on the way, through a typed array's `buffer`, keeps them and its buffer across a suspend.
#[test]
fn a_suspended_run_keeps_the_typed_arrays_it_made_on_the_way() {
    let (called, resumed) = (
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let (c, r) = (called.clone(), resumed.clone());
    let rt = Runtime::make().globals(move |_| {
        let (c, r) = (c.clone(), r.clone());
        [(
            "wait",
            HostFunction::new_async(move |_, _| {
                c.store(true, std::sync::atomic::Ordering::SeqCst);
                let r = r.clone();
                async move {
                    if !r.load(std::sync::atomic::Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                    Ok(HostValue::Number(1.0))
                }
            })
            .idempotent(),
        )]
    });
    let code = "const u = new Uint8Array([1, 2]); const b = u.buffer; await wait(); new Uint8Array(b)[0] = 5; \
                return [String(b), b.byteLength, u.buffer === b, u[0], b.constructor.name, new b.constructor(4).byteLength]";
    let program = rt.program(code, &psychoscript::ProgramOptions::new());
    let suspender = program.suspender();
    let asking = std::thread::spawn(move || {
        while !called.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        suspender.suspend(None)
    });
    let psychoscript::RunOutcome::Suspended(saved) = program.run_resumable().unwrap() else {
        panic!("not suspended")
    };
    asking.join().unwrap().unwrap();
    resumed.store(true, std::sync::atomic::Ordering::SeqCst);
    let resumed = rt
        .resume_bytes(&psychoscript::to_bytes(&saved.state))
        .unwrap()
        .run_resumable()
        .unwrap();
    let psychoscript::RunOutcome::Done(o) = resumed else {
        panic!("suspended again")
    };
    assert_eq!(
        o.result.unwrap().to_json(),
        json!(["[object ArrayBuffer]", 2, true, 5, "ArrayBuffer", 4])
    );
}

#[test]
fn typed_array_fill_all_element_sizes_subranges_and_offset_views() {
    let rt = Runtime::make();
    // 1-, 2-, 4-, and 8-byte typed arrays: zero fill, uniform-byte fill, non-uniform pattern fill,
    // subranges (positive, negative, empty/inverted), and offset views leaving surrounding buffer untouched.
    let v = value(
        &rt,
        r#"
        const out = [];

        // 1-byte: Uint8Array, Int8Array, Uint8ClampedArray
        const u8 = new Uint8Array([1, 2, 3, 4, 5, 6]);
        u8.fill(0, 1, 4);
        u8.fill(255, 4, 6);
        u8.fill(9, 4, 2); // empty range (start > end) is a no-op
        u8.fill(257, 0, 1); // wraps to 1
        out.push(Array.from(u8));

        const i8 = new Int8Array(6);
        i8.fill(-1, 1, 5);
        i8.fill(42, -3, -1);
        out.push(Array.from(i8));

        const u8c = new Uint8ClampedArray(5);
        u8c.fill(300, 0, 2);
        u8c.fill(-5, 2, 3);
        u8c.fill(2.5, 3, 4);
        u8c.fill(1.5, 4, 5);
        out.push(Array.from(u8c));

        // 2-byte: Uint16Array, Int16Array, Float16Array
        const u16 = new Uint16Array(6);
        u16.fill(0x1234, 1, 5);
        u16.fill(0, 2, 4);
        u16.fill(0xffff, 5, 6);
        out.push(Array.from(u16));

        const i16 = new Int16Array(5);
        i16.fill(-1, 0, 5); // uniform 0xff bytes
        i16.fill(-12345, 1, 4); // non-uniform 2-byte pattern
        out.push(Array.from(i16));

        const f16 = new Float16Array(4);
        f16.fill(1.5, 1, 3);
        out.push(Array.from(f16));

        // 4-byte: Uint32Array, Int32Array, Float32Array
        const u32 = new Uint32Array(6);
        u32.fill(0x12345678, 0, 6);
        u32.fill(0, 1, 3);
        u32.fill(0xffffffff, 4, 5);
        out.push(Array.from(u32));

        const i32 = new Int32Array(5);
        i32.fill(-1, 0, 5);
        i32.fill(-0x1234567, 1, 4);
        out.push(Array.from(i32));

        const f32 = new Float32Array(5);
        f32.fill(3.25, 1, 4);
        f32.fill(0, 2, 3);
        out.push(Array.from(f32));

        // 8-byte: Float64Array, BigInt64Array, BigUint64Array
        const f64 = new Float64Array(5);
        f64.fill(1.23456789012345, 1, 4);
        f64.fill(0, 2, 3);
        out.push(Array.from(f64));

        const bi64 = new BigInt64Array(4);
        bi64.fill(-1n, 0, 4); // uniform 0xff
        bi64.fill(0x0102030405060708n, 1, 3); // non-uniform 8-byte
        out.push(Array.from(bi64).map(String));

        const bu64 = new BigUint64Array(4);
        bu64.fill(0x1111111111111111n, 0, 2); // uniform 0x11
        bu64.fill(0xdeadbeefcafebaben, 2, 4); // non-uniform 8-byte
        out.push(Array.from(bu64).map(String));

        // Offset views: surrounding buffer bytes must stay untouched
        const buf = new ArrayBuffer(32);
        const all = new Uint8Array(buf);
        all.fill(0xaa);
        new Uint32Array(buf, 8, 3).fill(0x01020304);
        new Uint16Array(buf, 20, 2).fill(0x5566);
        new Uint8Array(buf, 26, 2).fill(0x77);
        out.push(Array.from(all));

        // Same-kind set (including overlapping views on one buffer)
        const sbuf = new ArrayBuffer(24);
        const words = new Uint32Array(sbuf);
        words.set([10, 20, 30, 40, 50, 60]);
        // Forward overlap: copy [0..4] to [2..6] -> [10, 20, 10, 20, 30, 40]
        words.set(words.subarray(0, 4), 2);
        const afterFwd = Array.from(words);
        // Backward overlap: copy [2..6] to [0..4] -> [10, 20, 30, 40, 30, 40]
        words.set(words.subarray(2, 6), 0);
        const afterBwd = Array.from(words);
        // Different buffer same-kind set
        const dst = new Uint32Array(6);
        dst.set(words);
        out.push(afterFwd, afterBwd, Array.from(dst));

        return out;
        "#,
    );
    assert_eq!(
        v,
        json!([
            [1, 0, 0, 0, 255, 255],
            [0, -1, -1, 42, 42, 0],
            [255, 255, 0, 2, 2],
            [0, 0x1234, 0, 0, 0x1234, 0xffff],
            [-1, -12345, -12345, -12345, -1],
            [0, 1.5, 1.5, 0],
            [
                0x12345678u32,
                0,
                0,
                0x12345678u32,
                0xffffffffu32,
                0x12345678u32
            ],
            [-1, -0x1234567, -0x1234567, -0x1234567, -1],
            [0, 3.25, 0, 3.25, 0],
            [0, 1.23456789012345, 0, 1.23456789012345, 0],
            ["-1", "72623859790382856", "72623859790382856", "-1"],
            [
                "1229782938247303441",
                "1229782938247303441",
                "16045690984503098046",
                "16045690984503098046"
            ],
            [
                0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0x04, 0x03, 0x02, 0x01, 0x04, 0x03,
                0x02, 0x01, 0x04, 0x03, 0x02, 0x01, 0x66, 0x55, 0x66, 0x55, 0xaa, 0xaa, 0x77, 0x77,
                0xaa, 0xaa, 0xaa, 0xaa
            ],
            [10, 20, 10, 20, 30, 40],
            [10, 20, 30, 40, 30, 40],
            [10, 20, 30, 40, 30, 40]
        ])
    );

    // Same-buffer set edge cases: invalid offsets (negative, ±Infinity, OOB, empty+Infinity),
    // truncating offsets (NaN, -0.5 -> 0), and BigInt64Array <-> BigUint64Array overlapping set.
    let edges = value(
        &rt,
        r#"
        const capture = (fn) => {
            try {
                fn();
                return "ok";
            } catch (e) {
                return e.name + ": " + e.message;
            }
        };
        const buf = new ArrayBuffer(24);
        const w = new Uint32Array(buf);
        w.set([1, 2, 3, 4, 5, 6]);
        const errs = [
            capture(() => w.set(w.subarray(0, 2), -1)),
            capture(() => w.set(w.subarray(0, 2), Infinity)),
            capture(() => w.set(w.subarray(0, 2), -Infinity)),
            capture(() => w.set(w.subarray(0, 4), 3)),
            capture(() => w.set(w.subarray(0, 0), Infinity)),
        ];
        // NaN and -0.5 truncate to 0
        w.set(w.subarray(4, 6), NaN);
        const afterNan = Array.from(w);
        w.set(w.subarray(2, 4), -0.5);
        const afterNegHalf = Array.from(w);

        // BigInt64Array <-> BigUint64Array overlapping same-buffer set (two's complement bits)
        const bbuf = new ArrayBuffer(32);
        const bi = new BigInt64Array(bbuf);
        const bu = new BigUint64Array(bbuf);
        bi.set([-1n, -2n, 3n, 4n]);
        // Forward overlap across signed/unsigned views: copy bi[0..3] into bu[1..4]
        bu.set(bi.subarray(0, 3), 1);
        const afterBigFwd = [Array.from(bi).map(String), Array.from(bu).map(String)];
        // Backward overlap across unsigned/signed views: copy bu[1..4] into bi[0..3]
        bi.set(bu.subarray(1, 4), 0);
        const afterBigBwd = [Array.from(bi).map(String), Array.from(bu).map(String)];

        return [errs, afterNan, afterNegHalf, afterBigFwd, afterBigBwd];
        "#,
    );
    assert_eq!(
        edges,
        json!([
            [
                "RangeError: Uint32Array.set: the source does not fit at that offset.",
                "RangeError: Uint32Array.set: the source does not fit at that offset.",
                "RangeError: Uint32Array.set: the source does not fit at that offset.",
                "RangeError: Uint32Array.set: the source does not fit at that offset.",
                "RangeError: Uint32Array.set: the source does not fit at that offset."
            ],
            [5, 6, 3, 4, 5, 6],
            [3, 4, 3, 4, 5, 6],
            [
                ["-1", "-1", "-2", "3"],
                [
                    "18446744073709551615",
                    "18446744073709551615",
                    "18446744073709551614",
                    "3"
                ]
            ],
            [
                ["-1", "-2", "3", "3"],
                ["18446744073709551615", "18446744073709551614", "3", "3"]
            ]
        ])
    );
}

#[test]
fn buffer_copy_bytes_from_caps_byte_length_at_max_array_len() {
    let rt = Runtime::make();
    let v = value(
        &rt,
        "const f = new Float64Array(2_000_000); let err = null; try { Buffer.copyBytesFrom(f); } catch (e) { err = [e.name, e.message]; } return [err, Buffer.copyBytesFrom(f, 0, 4).length, Buffer.copyBytesFrom(f, 0, 1_250_000).length]",
    );
    assert_eq!(
        v,
        json!([["RangeError", "Invalid array length"], 32, 10_000_000])
    );
}

#[test]
fn element_index_boundaries_and_sparse_fallback() {
    let rt = Runtime::make();
    let v = value(
        &rt,
        r#"
        const arr = [10, 20, 30];
        const nz = -0;
        const zero = 0;
        const frac = 1.5;
        const neg = -1;
        const i31max = 2147483647;
        const i31 = 2147483648;
        const u32maxm1 = 4294967294;
        const nan = NaN;
        const pinf = Infinity;
        const ninf = -Infinity;

        // Read/write through local-offset, drop, value-producing, and local-to-local element ops.
        const rNz = arr[nz];
        arr[nz] = 11;
        const kept = (arr[zero] = 12);
        arr[i31] = 77;
        const rI31 = arr[i31];
        const rI31Off = arr[i31max + 1];
        const lenAfterI31 = arr.length;

        arr[i31max + 1] = 88;
        const rI31Updated = arr[i31];

        arr[u32maxm1] = 99;
        const rU32MaxM1 = arr[u32maxm1];
        const lenAfterU32 = arr.length;

        const u32max = 4294967295;
        const u32over = 4294967296;
        arr[u32max] = 101;
        arr[u32over] = 102;
        const plainHigh = [arr[u32max], arr[u32over], arr.length];

        const nonIdx = [arr[frac], arr[neg], arr[nan], arr[pinf], arr[ninf]];

        const u8 = new Uint8Array([5, 6, 7]);
        const u8Nz = u8[nz];
        u8[nz] = 42;
        u8[i31] = 99;
        u8[frac] = 99;
        u8[neg] = 99;
        u8[nan] = 99;
        u8[pinf] = 99;
        u8[ninf] = 99;
        const u8Reads = [
            u8[0], u8[i31], u8[i31max + 1], u8[frac], u8[neg], u8[nan], u8[pinf], u8[ninf],
        ];

        return [
            rNz, kept, arr[0], rI31, rI31Off, lenAfterI31, rI31Updated, rU32MaxM1, lenAfterU32,
            plainHigh, nonIdx, u8Nz, u8Reads,
        ];
        "#,
    );
    assert_eq!(
        v,
        json!([
            10,
            12,
            12,
            77,
            77,
            2_147_483_649u64,
            88,
            99,
            4_294_967_295u64,
            [101, 102, 4_294_967_295u64],
            [null, null, null, null, null],
            5,
            [42, null, null, null, null, null, null, null],
        ])
    );
}

#[test]
fn bitwise_to_int32_unsigned_32bit_and_safe_int_boundaries() {
    let rt = Runtime::make();
    let v = value(
        &rt,
        r#"
        const pack = (r, g, b) => (r | (g << 8) | (b << 16) | 0xff000000) >>> 0;
        const words = new Uint32Array(2);
        words[0] = pack(0x12, 0x34, 0x56);
        words[1] = (0xdeadbeef ^ 0x00ff00ff) >>> 0;
        return [
            words[0],
            words[1],
            0x80000000 | 0,
            0xff000000 | 0,
            0xffffffff | 0,
            ~0xff000000,
            4294967301 | 0,
            -4294967301 | 0,
            9007199254740991 | 0,
            -9007199254740991 | 0,
            9007199254740992 | 0,
            -9007199254740992 | 0,
            NaN | 0,
            Infinity | 0,
            -Infinity | 0,
        ];
        "#,
    );
    assert_eq!(
        v,
        json!([
            0xff56_3412u32,
            0xde52_be10u32,
            i32::MIN,
            -16_777_216,
            -1,
            0x00ff_ffff,
            5,
            -5,
            -1,
            1,
            0,
            0,
            0,
            0,
            0,
        ])
    );
}

#[test]
fn local_store_typed_array_loads_stores_subarrays_oob_nan_and_neg_zero() {
    let rt = Runtime::make();
    let v = value(
        &rt,
        r#"
        function checkFloats(Ctor) {
            const arr = new Ctor(6);
            arr[0] = 1.5;
            arr[1] = -0.0;
            arr[2] = NaN;
            arr[3] = -4.25;
            arr[4] = 8.5;
            arr[5] = Infinity;
            const i = 0;
            const v0 = arr[i];
            const v2 = arr[i + 2];
            const j = 1;
            const negZero = arr[j];
            const v3 = arr[j + 2];
            const k = 4;
            const oob = arr[k + 2];
            const oobDirect = arr[k + 5];
            const sub = arr.subarray(2, 5);
            const si = 0;
            const sv0 = sub[si];
            const sv2 = sub[si + 2];
            const soob = sub[si + 3];
            sub[1] = -0.0;
            const subNegZero = arr[3];
            return [
                v0,
                Number.isNaN(v2),
                Object.is(negZero, -0),
                v3,
                oob === undefined,
                oobDirect === undefined,
                Number.isNaN(sv0),
                sv2,
                soob === undefined,
                Object.is(subNegZero, -0),
            ];
        }

        function checkInts(Ctor, inputs) {
            const arr = new Ctor(inputs.length);
            for (let idx = 0; idx < inputs.length; idx++) {
                arr[idx] = inputs[idx];
            }
            const i = 0;
            const v0 = arr[i];
            const v2 = arr[i + 2];
            const j = 1;
            const v1 = arr[j];
            const v3 = arr[j + 2];
            const oob = arr[i + 10];
            const sub = arr.subarray(1, 4);
            const sv0 = sub[i];
            const sv2 = sub[i + 2];
            const soob = sub[i + 3];
            const negZeroIsPosZero = Object.is(v1, 0);
            return [v0, v1, v2, v3, oob === undefined, sv0, sv2, soob === undefined, negZeroIsPosZero];
        }

        function checkArithLocalStore(a, b, s) {
            const add = a + b;
            const sub = a - b;
            const mul = a * b;
            const div = a / b;
            const addI = a + 7;
            const subI = a - 3;
            const subImm = 20 - a;
            const mulI = a * 4;
            const divI = a / 2;
            const strAdd = s + 7;
            const obj = { valueOf() { return 5; } };
            const objSubImm = 12 - obj;
            const objAdd = obj + b;
            return [add, sub, mul, div, addI, subI, subImm, mulI, divI, strAdd, objSubImm, objAdd];
        }

        // Non-canonical negative f32 NaN payloads written via aliasing Uint32Array must still
        // canonicalize to NaN (never collide with negative-qNaN Slot tags) on LocalStore loads.
        const rawNanBuf = new ArrayBuffer(8);
        const rawNanU32 = new Uint32Array(rawNanBuf);
        const rawNanF32 = new Float32Array(rawNanBuf);
        rawNanU32[0] = 0xffff_ffff;
        rawNanU32[1] = 0xffc0_0000;
        const ni = 0;
        const negNan0 = rawNanF32[ni];
        const negNan1 = rawNanF32[ni + 1];
        if (typeof negNan0 !== "number" || !Number.isNaN(negNan0) || typeof negNan1 !== "number" || !Number.isNaN(negNan1)) {
            throw new Error("non-canonical f32 NaN was not canonicalized");
        }

        return [
            checkFloats(Float32Array),
            checkFloats(Float64Array),
            checkInts(Int32Array, [-2147483648, -0.0, NaN, 2147483647, -7]),
            checkInts(Uint32Array, [4294967295, -0.0, NaN, 7, -1]),
            checkInts(Uint8Array, [255, -0.0, NaN, 300, -1]),
            checkInts(Uint8ClampedArray, [255, -0.0, NaN, 300, -5]),
            checkInts(Uint16Array, [65535, -0.0, NaN, 65537, -1]),
            checkArithLocalStore(10, 4, "n="),
        ];
        "#,
    );
    assert_eq!(
        v,
        json!([
            [1.5, true, true, -4.25, true, true, true, 8.5, true, true],
            [1.5, true, true, -4.25, true, true, true, 8.5, true, true],
            [
                -2147483648,
                0,
                0,
                2147483647,
                true,
                0,
                2147483647,
                true,
                true
            ],
            [4294967295u32, 0, 0, 7, true, 0, 7, true, true],
            [255, 0, 0, 44, true, 0, 44, true, true],
            [255, 0, 0, 255, true, 0, 255, true, true],
            [65535, 0, 0, 1, true, 0, 1, true, true],
            [14, 6, 40, 2.5, 17, 7, 10, 40, 5, "n=7", 7, 9],
        ])
    );
}

#[test]
fn crafted_snapshot_overflowing_bytes_view_reads_undef_and_ignores_writes() {
    let rt = Runtime::make();
    let (sess, started) = rt.session(
        r#"
        const backing = new ArrayBuffer(16);
        const raw = new Uint8Array(backing);
        for (let i = 0; i < 16; i++) raw[i] = i + 1;
        const views = [
            new Uint8Array(backing, 0, 4),
            new Uint8ClampedArray(backing, 0, 4),
            new Uint16Array(backing, 0, 4),
            new Uint32Array(backing, 0, 4),
            new Int32Array(backing, 0, 4),
            new Float32Array(backing, 0, 4),
            new Float64Array(backing, 0, 2),
        ];
        return {
            probe() {
                const ok = [];
                for (let k = 0; k < views.length; k++) {
                    const a = views[k];
                    const i = 0;
                    const v0 = a[i];
                    const v1 = a[i + 1];
                    const big = 1073741824;
                    const vb = a[big];
                    a[i] = 99;
                    a[i + 1] = 99;
                    a[big] = 99;
                    ok.push(
                        v0 === undefined
                            && v1 === undefined
                            && vb === undefined
                            && a[0] === undefined,
                    );
                }
                return [ok, Array.from(raw)];
            },
        };
        "#,
        &psychoscript::ProgramOptions::new(),
    );
    started.result.unwrap();
    let mut saved = sess.save().unwrap();
    // Corrupt every typed-array view in `views` (length <= 4, not the 16-byte `raw` or ArrayBuffer)
    // so `start + i * elem_size` would overflow `usize` without checked slicing.
    let heap = saved.0["state"]["heap"].as_array_mut().unwrap();
    let mut mutated = 0usize;
    for entry in heap.iter_mut() {
        let Some(kind) = entry.get_mut(3).and_then(|v| v.as_array_mut()) else {
            continue;
        };
        if kind.first().and_then(|v| v.as_str()) == Some("y")
            && kind.get(4).and_then(|v| v.as_bool()) == Some(false)
            && kind.get(3).and_then(|v| v.as_u64()).is_some_and(|n| n <= 4)
        {
            kind[2] = json!(usize::MAX - 2);
            kind[3] = json!(usize::MAX);
            mutated += 1;
        }
    }
    assert_eq!(mutated, 7);

    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in serde_json::to_vec(&saved.0["state"]).unwrap() {
        h ^= byte as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    saved.0["header"]["state"] = json!(format!("{h:016x}"));

    let mut restored = rt.restore_session(&saved).unwrap();
    let out = restored.call("probe", &[]).result.unwrap().to_json();
    assert_eq!(
        out,
        json!([
            [true, true, true, true, true, true, true],
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        ])
    );
}
