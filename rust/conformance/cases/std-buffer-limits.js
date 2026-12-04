// No Buffer may be longer than an array may be: 10,000,000 bytes.
const t = (f) => { try { return f().length } catch (e) { return [e.name, e.message, e.code ?? null] } }
const big = Buffer.alloc(5_000_000)
return [t(() => Buffer.alloc(10_000_000)), t(() => Buffer.alloc(10_000_001)), t(() => Buffer.alloc(10_000_001, 1)),
  t(() => Buffer.allocUnsafe(500_000_000)), t(() => Buffer.allocUnsafeSlow(10_000_001)), t(() => Buffer.concat([], 10_000_001)),
  t(() => Buffer.concat([big, big])), t(() => Buffer.concat([big, big, Buffer.of(1)])), t(() => Buffer.concat([big, big, big], 10_000_000)),
  t(() => Buffer.concat(Array(1000).fill(big))), t(() => Buffer.concat(Array(1000).fill(big), 10)),
  (() => { const j = Buffer.concat([Buffer.of(1, 2), Buffer.of(3)], 5); return [...j] })(),
  t(() => Buffer.from({ length: 2, 0: 1 })), t(() => Buffer.from({ length: 10_000_001 })), t(() => Buffer.from({ length: -1 })),
  t(() => Buffer.from({ length: 2.5 })),
  t(() => { const a = []; a[50_000_000] = 1; return Buffer.from(a) }),
  t(() => { const a = []; a[50_000_000] = 1; return Buffer.from({ type: "Buffer", data: a }) }),
  t(() => { const a = []; a[10_000_000] = Buffer.of(1); return Buffer.concat(a) }),
  t(() => Buffer.from("a".repeat(10_000_001))),
  t(() => Buffer.from("€".repeat(5_000_000))),
  t(() => Buffer.from("a".repeat(6_000_000), "utf16le")),
  t(() => Buffer.from("A".repeat(14_000_000), "base64"))]
