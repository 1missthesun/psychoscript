// A template literal or tagged template used as a tag (usually an unescaped backtick inside a template literal)
// raises a catchable TypeError pointing at the following template's opening backtick.
const attempt = (f) => {
  try {
    return { ok: true, value: f() }
  } catch (e) {
    return { ok: false, isTypeError: e instanceof TypeError, name: e.name, message: e.message, stack: e.stack }
  }
}
const dead = () => {
  if (false) {
    `a``b`
  }
  return 42
}
const curry = (a) => (b) => a[0] + b[0]
const o = { f: 1 }
const f = 1
const mk = () => `a`
const multiline = () => `line 1
line 2 ``x`` line 3`
const fenced = () => {
  return `hello
```
foo
```
end`
}
return {
  doubled: attempt(() => `a ``b`` c`),
  adjacent: attempt(() => `a``b`),
  nested: attempt(() => `a``b``c`),
  parenthesized: attempt(() => (`a`)`b`),
  multiline: attempt(multiline),
  fenced: attempt(fenced),
  rawChained: attempt(() => String.raw`a ``b`` c`),
  curried: curry`hello ``world`,
  dead: dead(),
  stringTag: attempt(() => "a"`b`),
  exprTag: attempt(() => ("a" + `b`)`c`),
  identTag: attempt(() => f`a`),
  memberTag: attempt(() => o.f`a`),
  callTag: attempt(() => mk()`b`),
  callTemplate: attempt(() => (`a`)()),
  newTemplate: attempt(() => new (`a`)()),
}
