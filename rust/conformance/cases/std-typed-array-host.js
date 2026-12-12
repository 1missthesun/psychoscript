// The typed arrays besides Uint8Array at the host: a host function gets the bytes they view, they hold their values
// and shared memory across awaits (where the round-trip mode saves and restores the run), and come back as their kind.
const buffer = new ArrayBuffer(16)
const f = new Float64Array(buffer, 8, 1)
const i = new Int16Array(buffer)
f[0] = -2.5
const big = new BigUint64Array([2n ** 64n - 1n])
const sums = [tools.upload(new Int16Array([258, -1])), tools.upload(i.subarray(4)), tools.upload(big), tools.upload(new Uint8ClampedArray([300]))]
await tools.echo({ id: 1 })
i[4] = 7
await tools.echo({ id: 2 })
const out = [sums, [...f].join(), i.join(), f.buffer === i.buffer, big.join(), [...new Uint8Array(buffer, 8)].join()]
const back = await tools.echo({ id: new Float32Array([1.5, 2]).subarray(1) })
out.push(back instanceof Float32Array, back.join())
return out
