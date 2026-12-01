import { cases, selfCases } from "./history.js"
import { agents } from "./agents.js"

const snapshotCode = `let at = 0
while (!snapshotDone()) {
  at = (at + 1) % rows.length
}
return rows.length`

/** Programs the cells time. Sentinels are the targets a polluted history slows down on JSC when `Vm.exec` is stuck in a bad compile. */
export const targets: Readonly<Record<string, string>> = {
  loop: selfCases.loop,
  closures: selfCases.closures,
  classes: selfCases.classes,
  classFields: `class Record {
  id = 0
  name = ""
  tags = undefined
  constructor(id, name) { this.id = id; this.name = name }
}
let total = 0
for (let i = 0; i < 100000; i++) {
  const row = new Record(i, "row" + (i % 10))
  total += row.id + row.name.length
}
return total`,
  fib: selfCases.fib,
  closureCall: cases.closureCall,
  protoMethod: cases.protoMethod,
  forLoop: cases.forLoop,
  objects: selfCases.objects,
  sort: selfCases.sort,
  strings: selfCases.strings,
  regex: selfCases.regex,
  regexTest: `const re = /request (?:ok|failed with code \\d+) path=\\/api\\/v1\\/item\\/\\d+/
const text = "worker1 123: request failed with code 404 path=/api/v1/item/123"
let n = 0
for (let i = 0; i < 200000; i++) if (re.test(text)) n++
return n`,
  filterCb: selfCases.filterCb,
  propRead: cases.propRead,
  accessors: `const o = { _v: 1, get v() { return this._v }, set v(x) { this._v = x } }
const p = Object.create(o)
let sum = 0
for (let i = 0; i < 100000; i++) { p.v = i; sum += p.v + o.v }
return sum`,
  // Generator-heavy code, as Effect-style programs run it: nested `yield*` through an Effect.gen-like runner,
  // generators chained with for-of, and async generators with for await.
  effectGen: `// Effect.gen style: effects are objects whose [Symbol.iterator] is a generator yielding the effect itself, so a
// program yield*s them through nested generators, and a runner drives every generator (as Effect v3 does).
class Eff {
  constructor(tag, value) { this.tag = tag; this.value = value }
  *[Symbol.iterator]() { return yield this }
}
const succeed = (value) => new Eff("succeed", value)
const sync = (f) => new Eff("sync", f)
const gen = (f) => new Eff("gen", f)
const run = (eff) => {
  if (eff.tag === "succeed") return eff.value
  if (eff.tag === "sync") return eff.value()
  const it = eff.value()
  let r = it.next()
  while (!r.done) r = it.next(run(r.value))
  return r.value
}
const step = (i) => gen(function* () {
  const a = yield* succeed(i)
  const b = yield* sync(() => a * 2)
  return a + b
})
const pair = (i) => gen(function* () {
  const x = yield* step(i)
  const y = yield* step(x % 7)
  return x + y
})
const program = gen(function* () {
  let total = 0
  for (let i = 0; i < 30000; i++) total = (total + (yield* pair(i))) % 1000003
  return total
})
return run(program)`,
  genIter: `function* range(n) { for (let i = 0; i < n; i++) yield i }
function* evens(src) { for (const x of src) if (x % 2 === 0) yield x }
function* pairs(src) { let prev = 0; for (const x of src) { yield [prev, x]; prev = x } }
let s = 0
for (const [a, b] of pairs(evens(range(1000000)))) s = (s + a + b) % 1000003
return s`,
  asyncGen: `async function* ticks(n) { for (let i = 0; i < n; i++) yield i }
async function* doubled(src) { for await (const x of src) yield x * 2 }
let s = 0
for await (const x of doubled(ticks(100000))) s = (s + x) % 1000003
return s`,
  // Built-in iteration over the collections agent programs transform, including loop-head destructuring and spread.
  iteration: `const n = 3000
const xs = Array.from({ length: n }, (_, i) => (i * 37) % 1009)
const text = "abcdefghijklmnopqrstuvwxyz0123456789".repeat(100)
const map = new Map(xs.map((x, i) => [i, x]))
const set = new Set(xs)
const record = Object.fromEntries(xs.map((x, i) => ["k" + i, x]))
let sum = 0
for (let round = 0; round < 6; round++) {
  for (const x of xs) sum = (sum + x) % 1000003
  for (const ch of text) sum = (sum + ch.codePointAt(0)) % 1000003
  for (const [key, value] of map) sum = (sum + key + value) % 1000003
  for (const value of set) sum = (sum + value) % 1000003
  for (const [key, value] of Object.entries(record)) sum = (sum + key.length + value) % 1000003
  for (const key of Object.keys(record)) sum = (sum + key.length) % 1000003
  for (const value of Object.values(record)) sum = (sum + value) % 1000003
  for (const [index, value] of xs.entries()) sum = (sum + index + value) % 1000003
}
const spread = [...xs, ...set, ...map.keys(), ...text]
for (const [index, value] of spread.entries()) if (index % 1000 === 0) sum = (sum + String(value).length) % 1000003
return [sum, spread.length]`,
  // Common shapes of compute in agent-style programs, with generated inputs.
  rewrite: `// Rule rewriting: apply ordered string rules to every word of a generated list, many times, and count the changes.
const letters = "abcdefghiklmnoprstuvz"
const words = Array.from({ length: 2000 }, (_, i) => {
  let w = "", x = i * 7919 + 13
  for (let k = 0; k < 4 + (i % 6); k++) { x = (x * 1103515245 + 12345) % 2147483648; w += letters[x % letters.length] }
  return w
})
const rules = [["ka", "ga"], ["ti", "chi"], ["pp", "p"], ["s$", ""], ["^h", ""], ["ou", "u"], ["ae", "e"], ["([aeiou])\\\\1", "$1"]]
  .map(([from, to]) => ({ re: new RegExp(from, "g"), to }))
let changed = 0
let current = words
for (let round = 0; round < 6; round++) {
  current = current.map((w) => {
    let out = w
    for (const rule of rules) out = out.replace(rule.re, rule.to)
    if (out !== w) changed++
    return out + letters[round % letters.length]
  })
}
const freq = new Map()
for (const w of current) for (const ch of w) freq.set(ch, (freq.get(ch) ?? 0) + 1)
return [changed, current.join("").length, [...freq.entries()].sort((a, b) => b[1] - a[1]).slice(0, 3)]`,
  vecMath: `// Small vector math through map/reduce helpers: centroid, distances and nearest neighbours of generated 3D points.
const add = (a, b) => a.map((x, i) => x + b[i])
const sub = (a, b) => a.map((x, i) => x - b[i])
const scale = (a, k) => a.map((x) => x * k)
const dot = (a, b) => a.reduce((s, x, i) => s + x * b[i], 0)
const norm = (a) => Math.sqrt(dot(a, a))
const points = Array.from({ length: 300 }, (_, i) => [Math.sin(i * 0.7) * 10, Math.cos(i * 1.3) * 10, (i % 17) - 8])
const centroid = scale(points.reduce(add, [0, 0, 0]), 1 / points.length)
let nearest = 0
for (let i = 0; i < points.length; i += 5) {
  let best = Infinity
  for (let j = 0; j < points.length; j++) if (j !== i) best = Math.min(best, norm(sub(points[i], points[j])))
  nearest += best
}
const spread = points.map((p) => norm(sub(p, centroid))).reduce((a, b) => Math.max(a, b), 0)
return [Math.round(nearest * 1000), Math.round(spread * 1000)]`,
  numLoop: `// Plain numeric loop over regular arrays: a hash-mixing pass, a prefix sum and a histogram.
const n = 50000
const xs = new Array(n)
let h = 2166136261
for (let i = 0; i < n; i++) {
  h = (h ^ i) >>> 0
  h = Math.imul(h, 16777619) >>> 0
  xs[i] = h % 1000
}
let prefix = 0
const hist = new Array(10).fill(0)
for (let i = 0; i < n; i++) { prefix = (prefix + xs[i]) % 1000003; hist[Math.floor(xs[i] / 100)]++ }
return [prefix, hist]`,
  numConvert: `// Parse and format numbers as agent-style text processing does: parseInt, parseFloat, Number and String
// on generated fields, then toFixed and radix toString for output.
let sum = 0
let len = 0
for (let i = 0; i < 30000; i++) {
  const field = String(i * 7)
  sum += parseInt(field, 10) + parseFloat(field + ".25") + Number(field)
  len += (i / 7).toFixed(2).length + i.toString(16).length
}
return [sum, len]`,
  search: `// Recursive search with backtracking: count the solutions of 9 queens and find a subset of numbers with a given sum.
const queens = (n) => {
  let count = 0
  const place = (row, cols, d1, d2) => {
    if (row === n) { count++; return }
    for (let c = 0; c < n; c++) {
      const a = row + c, b = row - c + n
      if (cols[c] || d1[a] || d2[b]) continue
      cols[c] = d1[a] = d2[b] = true
      place(row + 1, cols, d1, d2)
      cols[c] = d1[a] = d2[b] = false
    }
  }
  place(0, [], [], [])
  return count
}
const nums = Array.from({ length: 22 }, (_, i) => (i * 37) % 53 + 1)
const subset = (i, left, picked) => {
  if (left === 0) return picked
  if (i === nums.length || left < 0) return null
  return subset(i + 1, left - nums[i], [...picked, nums[i]]) ?? subset(i + 1, left, picked)
}
return [queens(9), subset(0, 301, [])]`,
  // Capture a realistic object graph, encode it, restore it, and capture it again; or time restores alone.
  // The worker supplies `rows` as a binding and suspends at the loop's first safe point.
  snapshot: snapshotCode,
  snapshotResume: snapshotCode,
  agent: agents[0]!,
  empty: "return 1",
}

export const sentinels = ["classes", "protoMethod", "accessors"]
