// The methods every typed array kind has, on the kinds besides Uint8Array: slicing, views, copies, searches, sorts,
// iteration, the callback methods, and what they make.
const out = []
const f = new Float32Array([3.5, -1, NaN, 0, -0, 2, Infinity])
const i = new Int16Array([5, -3, 7, 1, 9, -32768, 32767])
out.push(f.at(-1), f.at(2), i.at(10), i.slice(1, 3).join(), i.slice(-2).join(), i.subarray(2, 4).join(), f.indexOf(NaN),
  f.includes(NaN), f.indexOf(0), f.indexOf(-0), f.lastIndexOf(0), i.indexOf("7"), i.includes(9, -3), i.lastIndexOf(5, undefined),
  i.lastIndexOf(9, -1), f.join(" "), String(f), i.toString(), [...i.keys()].join(), [...i.entries()].join("|"), [...i.values()].join(),
  [...f].length, Object.keys(i).join())
const v = i.subarray(1, 4)
v[0] = 100
out.push(i.join(), v.length, v.byteOffset, v.buffer === i.buffer, v instanceof Int16Array, i.slice(0, 2).buffer === i.buffer)
const sorted = new Float64Array([3, NaN, -0, 0, -Infinity, 1e300, -1, 0.5])
out.push([...sorted.toSorted()].map((x) => (Object.is(x, -0) ? "-0" : x)).join(), sorted.join(), sorted.sort() === sorted,
  [...sorted].map(String).join(), new Int8Array([3, 1, 2]).sort((a, b) => b - a).join(), new Uint32Array([1, 2, 3]).toReversed().join(),
  new Int8Array([1, 2, 3]).reverse().join(), new Int32Array([1, 2, 3]).with(-1, 9).join(), new Int32Array([1, 2, 3]).with(0, "8").join(),
  new Uint16Array([1, 2, 3, 4, 5]).copyWithin(0, 3).join(), new Uint16Array([1, 2, 3, 4, 5]).copyWithin(1, 0, 2).join(),
  new Int8Array(4).fill(200).join(), new Int8Array(4).fill(5, 1, -1).join(), new Uint8ClampedArray(3).fill(300).join(),
  new Float16Array([1.1, 65519, 1e-8]).join(), new BigInt64Array(3).fill(-2n).join(), new Float32Array(2).fill("1.5").join())
const s = new Int32Array([10, 9, 1, 2, 3])
out.push(s.map((x) => x * 1000000).join(), s.map((x) => x * 1000000) instanceof Int32Array, s.filter((x) => x > 4).join(),
  s.find((x) => x > 4), s.findIndex((x) => x > 100), s.findLast((x) => x > 4), s.findLastIndex((x) => x > 4), s.some((x) => x > 4),
  s.every((x) => x > 0), s.reduce((a, b) => a + b), s.reduceRight((a, b) => a + "," + b, ""),
  new Int8Array([1, 2]).map((x) => x * 200).join(), new BigUint64Array([1n, 2n]).map((x) => x * 3n).join(),
  new Float64Array([1, 2]).filter(() => true) instanceof Float64Array)
const seen = []
new Uint16Array([4, 5]).forEach((x, k, arr) => seen.push([x, k, arr.length]))
out.push(seen, Int16Array.from([1, 2, 3], (x, k) => x * 10 + k).join(), Float32Array.from({ length: 2, 0: 0.5 }, (x) => x ?? 7).join())
const buf = new ArrayBuffer(8)
const i32 = new Int32Array(buf)
const u8 = new Uint8Array(buf)
const f64 = new Float64Array(buf)
const dv = new DataView(buf)
i32[0] = -1
f64[0] = 1.5
dv.setInt16(6, -2)
out.push(u8.join(), i32.join(), i32.buffer === u8.buffer, new Int16Array(buf, 2, 2).join(), new Uint8Array(new Int16Array([258, -1]).buffer).join())
const t = new Int16Array([1, 2, 3, 4])
t.set(t.subarray(0, 2), 1)
out.push(t.join())
t.set(new Uint8Array([200, 255]), 2)
out.push(t.join())
t.set([7], 0)
const clone = structuredClone({ a: t, c: new BigInt64Array([5n]) })
clone.a[1] = 42
out.push(clone.a.join(), clone.a instanceof Int16Array, clone.c.join(), t.join())
const rand = new Int32Array(4)
out.push(crypto.getRandomValues(rand) === rand, typeof Buffer === "undefined" ? null : [...Buffer.copyBytesFrom(new Int16Array([0x0102, 0x0304]))].join())
console.log(new Int16Array([1, -2]), new Float32Array([0.5]), new BigInt64Array([1n, -2n]), new Uint8ClampedArray(0))
console.log(String(new Float32Array([0.1])), [new Int8Array([1])])
return out
