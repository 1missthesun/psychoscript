// The typed arrays besides Uint8Array: each kind's element conversion (wrapping, clamping, rounding, BigInts),
// construction from lengths, values, iterables, array-likes, other kinds and buffers, and what they show.
const kinds = [Int8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float16Array,
  Float32Array, Float64Array]
const values = [0, -0, 1, -1, 1.5, 2.5, -1.5, 127, 128, 255, 256, -129, 65504, 65520, 2 ** 31, 2 ** 32 + 3, 1e40, -1e-50,
  0.1, NaN, Infinity, -Infinity, "7", "x", true, null, undefined, [9], {}]
const show = (x) => (typeof x === "bigint" ? x + "n" : Object.is(x, -0) ? "-0" : String(x))
const out = {}
for (const K of kinds) {
  const a = new K(values.length)
  values.forEach((v, i) => { a[i] = v })
  out[K.name] = [K.BYTES_PER_ELEMENT, K.prototype.BYTES_PER_ELEMENT, a.BYTES_PER_ELEMENT, a.length, a.byteLength,
    a.byteOffset, [...a].map(show).join(" "), [...K.from(values)].map(show).join(" "), K.of(1.9, -2.9).join(),
    K.length, K.name, Object.prototype.toString.call(a), a instanceof K, ArrayBuffer.isView(a), typeof a,
    Array.isArray(a), a.buffer.byteLength, String(new K([1, 2])), JSON.stringify(new K([3, -4])),
    Object.keys(new K(2)).join(), 1 in new K(2), 2 in new K(2), new K(3.7).length, new K("2").length, new K().length,
    [...new K(new Set([1, 2]))].join(), [...new K({ length: 2, 0: 5, 1: 6 })].join(), [...new K([1, 300])].join(),
    [...new K(new Float64Array([1.5, -300]))].join()]
}
for (const K of [BigInt64Array, BigUint64Array]) {
  const a = new K(5)
  a[0] = 1n; a[1] = -1n; a[2] = 2n ** 64n + 3n; a[3] = 2n ** 63n; a[4] = true
  out[K.name] = [K.BYTES_PER_ELEMENT, [...a].map(show).join(" "), K.of(5n, -5n).join(), String(K.from([1n, 2n])),
    [...new K(new K([7n]))].map(show).join(), Object.prototype.toString.call(a), a.byteLength, [...K.from(["9", false])].map(show).join(),
    a.indexOf(1n), a.indexOf(1), a.includes(-1n), a.lastIndexOf(3n), [...a.slice(1, 3)].map(show).join()]
}
const errors = []
for (const f of [() => new Int16Array(-1), () => Int32Array(2), () => new Float64Array(Infinity), () => new BigInt64Array([1]),
  () => new BigInt64Array(new Int8Array(1)), () => new Int8Array(new BigInt64Array(1)), () => BigUint64Array.of(1),
  () => Float32Array.of(1n), () => { new BigInt64Array(1)[0] = 1 }, () => { new Int8Array(1)[0] = 1n },
  () => new Int8Array({}).length, () => new Float32Array([1, 2]).set(new BigInt64Array(1)), () => Int16Array.from(null),
  () => Float64Array.from([1], 5), () => new Int16Array([1]).set([1, 2], 0), () => new Int16Array(2).set([1], 2),
  () => new Int16Array(2).set([1], -1), () => new Int16Array(new ArrayBuffer(3)), () => new Int32Array(new ArrayBuffer(8), 2),
  () => new Int32Array(new ArrayBuffer(8), 12), () => new Int32Array(new ArrayBuffer(8), -4), () => new Int32Array(new ArrayBuffer(8), 4, 2),
  () => new Int32Array(new ArrayBuffer(8), 0, -1), () => new Float64Array(new ArrayBuffer(16), 8).length,
  () => new Int16Array(new ArrayBuffer(6), 2, 2).length, () => new Int16Array(new ArrayBuffer(8), 8).length]) {
  try { errors.push(f()) } catch (e) { errors.push(e.name + ": " + e.message) }
}
out.errors = errors
return out
