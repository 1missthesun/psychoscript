// A class's implicit constructor never shows in a stack: the error is where the program wrote `new`, or the field
// initializer that made it.
const attempt = (f) => { try { return f() } catch (e) { return e.stack } }
class A extends Error {}
class B extends A {}
class F extends Error { x = 1 }
class W extends Error { constructor(m) { super(m) } }
class P { constructor() { this.s = new Error("p").stack } }
class C extends P {}
class Y extends P { y = 1 }
class I { s = new Error("i").stack }
class J extends I {}
class N { x = null.y }
function make() { return new B("b").stack }
return [
  new A("a").stack, make(), new F("f").stack, new W("w").stack, new C().s, new Y().s, new I().s, new J().s,
  attempt(() => new N()),
]
