// DataView: every type in both byte orders, its bounds and errors, conversion order, shared memory, clones, and
// its buffer across awaits (where the round-trip mode saves and restores the run).
const view = new DataView(new ArrayBuffer(24), 4)
const out = []
for (const [type, value] of [["Int8", -5], ["Uint8", 300], ["Int16", -1234], ["Uint16", 65000], ["Int32", -7e8],
  ["Uint32", 4e9], ["Float16", 1.1], ["Float32", Math.PI], ["Float64", -Math.E], ["BigInt64", -(2n ** 60n)],
  ["BigUint64", 2n ** 63n + 5n]]) {
  for (const little of [false, true]) {
    view["set" + type](3, value, little)
    out.push(String(view["get" + type](3, little)), String(view["get" + type](3, !little)))
  }
}
out.push([...new Uint8Array(view.buffer)].join(","), view.getInt16(), view.getUint8(19))
const buffer = new ArrayBuffer(8)
const v2 = new DataView(buffer, 2, 4)
out.push([v2.byteOffset, v2.byteLength, v2.buffer === buffer, new DataView(buffer, 8).byteLength,
  new DataView(buffer, 3).byteLength, ArrayBuffer.isView(v2), Object.prototype.toString.call(v2),
  v2 instanceof DataView, DataView.prototype.getUint16.length, DataView.prototype.setUint16.length])
const v3 = new DataView(new ArrayBuffer(4))
out.push([() => v3.getInt32(1), () => v3.setInt8(-1, 0), () => v3.getUint8(4), () => new DataView({}),
  () => new DataView(new Uint8Array(4)), () => DataView(new ArrayBuffer(1)), () => new DataView(new ArrayBuffer(4), 5),
  () => new DataView(new ArrayBuffer(4), 1, 4), () => v3.setBigInt64(0, 1n), () => v3.setBigUint64.call({}, 0, 1n),
  () => v3.setBigInt64(0, 1), () => v3.setInt8(0, 1n), () => new DataView(new ArrayBuffer(4), -1), () => new DataView(new ArrayBuffer(4), Infinity),
  () => new DataView(new ArrayBuffer(4), 1, -1), () => v3.getInt8(Infinity), () => v3.getInt8(2 ** 53), () => [...v3], () => v3[0], () => Object.keys(v3),
  () => JSON.stringify(v3), () => String(v3), () => class X extends DataView {}, () => { v3.byteLength = 1; return v3.byteLength },
  () => Object.getOwnPropertyDescriptor(DataView.prototype, "byteLength").get.call(v3), () => Object.getOwnPropertyDescriptor(DataView.prototype, "buffer").get.call({})]
  .map((f) => { try { return f() } catch (e) { return e.name + ": " + e.message } }))
const seen = []
const v4 = new DataView(new ArrayBuffer(2))
try { v4.setInt16({ valueOf: () => (seen.push("index"), 1) }, { valueOf: () => (seen.push("value"), 1) }) } catch (e) { seen.push(e.name) }
v4.setUint8({ valueOf: () => 1 }, { valueOf: () => 7 })
out.push([seen, v4.getUint8(1), v4.getInt8("1")])
const bytes = new TextEncoder().encode("hello")
const v5 = new DataView(bytes.buffer, 1, 3)
v5.setUint8(0, 69)
bytes[2] = 76
const copy = structuredClone(v5)
copy.setUint8(2, 0)
out.push([new TextDecoder().decode(bytes), v5.getUint8(1), new TextDecoder().decode(v5), copy.byteOffset, copy.buffer.byteLength, v5.getUint8(2)])
const f = new DataView(new ArrayBuffer(8))
for (const x of [65504, 65520, 65519.99, 1e-8, 5.96e-8, 2.98e-8, 2.99e-8, -0, NaN, 6.1e-5, 0.1, 1/3, -Infinity, 1e-30]) { f.setFloat16(0, x); out.push(f.getUint16(0) + ":" + f.getFloat16(0)) }
out.push(Object.getOwnPropertyNames(DataView.prototype).join(), DataView.name, DataView.length, typeof DataView)

const shared = new ArrayBuffer(8)
const head = new DataView(shared, 4)
const tail = new DataView(shared, 6, 2)
for (let i = 0; i < 3; i++) await null
head.setUint16(2, 0x0102)
for (let i = 0; i < 3; i++) await null
out.push([head.buffer === tail.buffer, tail.getUint16(0, true), head.byteOffset, [...new Uint8Array(shared)]])
return out
