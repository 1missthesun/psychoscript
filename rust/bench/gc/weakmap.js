// A WeakMap of a million entries, half of them for keys that die, and two chains of 100,000 entries, each value the
// next entry's key, one inserted in order and one in reverse, each kept only by its first key. Every event adds
// entries whose keys die, and garbage strings that keep cycles coming without nearing the 2M-object limit.
const wm = new WeakMap()
const live = []
for (let i = 0; i < 1000000; i++) {
  const k = { i }
  wm.set(k, "v" + i)
  if (i % 2 === 0) live.push(k)
}
const N = 100000
const head = { c: 0 }
let tail = head
for (let i = 1; i < N; i++) {
  const next = { c: i }
  wm.set(tail, next)
  tail = next
}
wm.set(tail, { end: "forward" })
tail = null
let reverse
{
  const keys = []
  for (let i = 0; i < N; i++) keys.push({ r: i })
  wm.set(keys[N - 1], { end: "reverse" })
  for (let i = N - 1; i > 0; i--) wm.set(keys[i - 1], keys[i])
  reverse = keys[0]
}
function walk(k) {
  let n = 0
  while (wm.has(k)) {
    k = wm.get(k)
    n++
  }
  return n + ":" + k.end
}
let n = 0
while (true) {
  const e = await nextEvent()
  if (e === null) {
    const got = [walk(head), walk(reverse), wm.get(live[12345])].join()
    if (got !== "100000:forward,100000:reverse,v24690") throw new Error(got)
    return got
  }
  for (let j = 0; j < 20; j++, n++) wm.set({ n }, { n })
  let s = ""
  for (let j = 0; j < 2000; j++) s = "g" + j
  render(String(n))
}
