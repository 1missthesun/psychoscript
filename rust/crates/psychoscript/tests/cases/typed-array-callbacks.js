// The callback, sort and copy methods every kind besides Uint8Array shares (#152's %TypedArray%.prototype), with the
// receiver's kind kept, live reads, a program valueOf on the indexes, and the kinds getRandomValues and decode take.
const f32 = new Float32Array([3, -1, NaN, 0.5, -0, 0])
const i16 = new Int16Array([5, -2, 9, 1])
const big = new BigInt64Array([3n, -7n, 2n])
const c8 = new Uint8ClampedArray([10, 200, 30])
const out = []
out.push(String(i16.map((x, i, a) => x * 10000 + i + a.length)), String(c8.map((x) => x * 1.5)))
out.push(String(big.map((x) => x * 2n)), String(big.filter((x) => x > 0n)), big.find((x) => x < 0n) === -7n)
out.push(i16.findIndex((x) => x > 5), i16.findLast((x) => x < 5), i16.findLastIndex((x) => x > 100))
out.push(i16.some((x) => x < 0), i16.every((x) => x < 10), String(big.reduce((a, x) => a + x)), i16.reduceRight((a, x) => a + "," + x, "r"))
let seen = ""
i16.forEach(function (x, i) { seen += this.p + x; if (i === 0) i16[1] = 7 }, { p: ":" })
out.push(seen)
await null
out.push(String(f32.toSorted()), Object.is(f32.toSorted()[1], -0), String(f32.toReversed()), String(f32))
out.push(String(i16.sort((a, b) => b - a)), String(big.sort()), String(c8.with(-1, 999)), String(big.with(0, 1n)))
const log = []
const v = (n) => ({ valueOf() { log.push(n); return n } })
out.push(String(new Uint32Array([1, 2, 3, 4, 5]).copyWithin(v(0), v(3), v(5))), String(new Float64Array([1, 2, 3]).with(v(1), v(9))), log.join())
const many = new Float64Array(2000).map((_, i) => i / 2)
await null
out.push(many.filter((x) => x % 100 === 0).length, many.reduce((a, x) => a + x), many.toSorted((a, b) => b - a)[0])
const errors = []
for (const fn of [
  () => new Int16Array().reduce((a) => a),
  () => big.map(() => 1),
  () => big.with(5, 1n),
  () => f32.sort(1),
  () => Float64Array.prototype.toSorted.call([2, 1]),
]) {
  try {
    fn()
    errors.push("ok")
  } catch (e) {
    errors.push(e.name + ": " + e.message)
  }
}
const ints = new Int32Array(4)
out.push(crypto.getRandomValues(ints) === ints, new TextDecoder().decode(new Int16Array(new TextEncoder().encode("héllo").buffer)))
return [out, errors]
