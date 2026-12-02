// Int8Array, Uint8ClampedArray, Int16Array, Float16Array, BigInt64Array and BigUint64Array over one buffer, written
// and read across awaits (where the round-trip mode saves and restores the run), as the reference's typed arrays give
// them (#152).
const buffer = new ArrayBuffer(16)
const i8 = new Int8Array(buffer, 0, 2)
const c8 = new Uint8ClampedArray(buffer, 2, 2)
const i16 = new Int16Array(buffer, 4, 2)
const f16 = new Float16Array(buffer, 8, 2)
const big = new BigInt64Array(buffer, 8, 1)
const ubig = new BigUint64Array(buffer)
i8.set([-129, 127.9])
c8.set([-5, 255.5])
for (let i = 0; i < 3; i++) await null
i16[0] = 40000
i16[1] = -1.5
f16.fill(0.1)
for (let i = 0; i < 3; i++) await null
const read = [String(i8), String(c8), String(i16), String(f16), String(big), String(ubig)]
big[0] = -1n
for (let i = 0; i < 3; i++) await null
return [read, String(f16), String(ubig), i8.buffer === ubig.buffer, [...big].map((n) => typeof n),
  String(BigUint64Array.of(1n, 2n ** 64n - 1n)), String(Int16Array.from(new Uint8ClampedArray([300, -3])))]
