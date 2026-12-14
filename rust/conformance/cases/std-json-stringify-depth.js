const nest = (n, v, wrap) => {
  let o = v
  for (let i = 0; i < n; i++) o = wrap(o)
  return o
}
const t = (f) => {
  try {
    return f()
  } catch (e) {
    return [e.name, e.message]
  }
}
const obj = (o) => ({ o })
const arr = (o) => [o]
return [
  t(() => JSON.stringify(nest(256, 1, obj)).length),
  t(() => JSON.stringify(nest(257, 1, obj)).length),
  t(() => JSON.stringify(nest(256, {}, obj)).length),
  t(() => JSON.stringify(nest(257, {}, obj)).length),
  t(() => JSON.stringify(nest(256, 1, arr)).length),
  t(() => JSON.stringify(nest(257, 1, arr)).length),
  t(() => JSON.stringify(nest(257, undefined, obj)).length),
  t(() => JSON.stringify(nest(256, 1, obj), (k, v) => v).length),
  t(() => JSON.stringify(nest(257, 1, obj), (k, v) => v).length),
  t(() => JSON.stringify(nest(260, 1, obj), null, 1).length),
  t(() => JSON.stringify(nest(260, { toJSON: () => 1 }, obj)).length),
  t(() => JSON.stringify([nest(20, { toJSON: () => 1 }, obj), nest(250, 1, obj)]).length),
]
