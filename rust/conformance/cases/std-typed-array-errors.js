// What the typed arrays besides Uint8Array refuse, and the errors they name.
const out = []
for (const f of [() => new Int16Array(2).map(5), () => new Int16Array(2).forEach(), () => new Int16Array(0).reduce((a, b) => a),
  () => new Int16Array(0).reduceRight((a, b) => a), () => new Int16Array(2).sort(3), () => new Int16Array(2).toSorted("x"),
  () => new Int16Array(2).with(2, 1), () => new Int16Array(2).with(-3, 1), () => Int16Array.prototype.at.call([1], 0),
  () => Int16Array.prototype.sort.call([1]), () => Int16Array.prototype.map.call([1], (x) => x), () => Int16Array.prototype.length,
  () => Float64Array.from([1], 2), () => JSON.stringify(new BigInt64Array(1)), () => JSON.stringify({ a: new Int8Array([1, 2]) }),
  () => new Float64Array(1).join({ toString: () => "-" }), () => crypto.getRandomValues(new Float32Array(1)), () => crypto.getRandomValues([1]),
  () => { const a = new Int8Array(2); a.length = 5; return a.length }, () => { "use strict"; const a = new Int8Array(2); a[5] = 1; return a[5] },
  () => delete new Int8Array(2)[0], () => Object.freeze(new Int8Array(0)).length,
  () => Object.getOwnPropertyDescriptor(new Int8Array([4]), 0), () => new Int8Array([1]).toSorted() instanceof Int8Array,
  () => Object.getPrototypeOf(Int8Array.prototype) === Object.prototype, () => Int8Array.prototype.constructor === Int8Array,
  () => typeof Int8Array.prototype[Symbol.iterator], () => Int32Array.prototype.set.length, () => Int32Array.from.length,
  () => new Int8Array(4).subarray(1).byteOffset, () => [...new Int8Array([1, 2]).entries()].length]) {
  try { out.push(f()) } catch (e) { out.push(e.name + ": " + e.message) }
}
const order = []
const index = (n) => ({ valueOf: () => (order.push("index " + n), n) })
out.push(new Int16Array([1, 2, 3]).with(index(1), { valueOf: () => (order.push("value"), 9) }).join(),
  new Int16Array([1, 2, 3, 4]).copyWithin(index(0), index(2)).join(), order)
try { new Int16Array(2).with(index(5), { valueOf: () => (order.push("late value"), 1) }) } catch (e) { out.push(e.name, order.slice(-2)) }
return out
