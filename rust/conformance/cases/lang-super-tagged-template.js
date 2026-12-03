// Tagged templates with `super.m` and `super[k]` tags bind `this` to the receiver.
const log = []
const sites = []
class Base {
  m(strings, ...values) {
    sites.push(strings)
    return [this.tag, strings, strings.raw, values]
  }
  get getterTag() {
    const seenThis = this.tag
    return function (strings, ...values) {
      return [seenThis, this.tag, strings[0], values[0]]
    }
  }
  static sm(strings, ...values) {
    return [this.name, strings, values]
  }
}

class Derived extends Base {
  constructor(tag) {
    super()
    this.tag = tag
  }
  staticMember() {
    return super.m`hi ${1 + 1}\n!`
  }
  computedMember() {
    const key = {
      toString() {
        log.push("key")
        return "m"
      },
    }
    return super[key]`yo ${(log.push("arg"), this.tag)}`
  }
  literalComputed() {
    return super["m"]`raw`
  }
  getterMember() {
    return super.getterTag`g=${9}`
  }
  arrowMember() {
    return (() => super.m`arr ${this.tag}`)()
  }
  parenMember() {
    return (super.m)`paren`
  }
  sameSite() {
    return super.m`same`
  }
  missingTag() {
    try {
      return super.missing`nope`
    } catch (e) {
      return e.name
    }
  }
  static staticCall() {
    return super.sm`st ${42}`
  }
}

const obj = {
  [Symbol.toStringTag]: "ObjTag",
  f() {
    return super.toString`ignored`
  },
}

const d = new Derived("D")
const rStatic = d.staticMember()
const rComputed = d.computedMember()
const rLitComputed = d.literalComputed()
const rGetter = d.getterMember()
const rArrow = d.arrowMember()
const rParen = d.parenMember()
const sBefore = sites.length
d.sameSite()
d.sameSite()
const sameSiteIdentity = sites[sBefore] === sites[sBefore + 1]
return [
  rStatic,
  rComputed,
  log,
  rLitComputed,
  rGetter,
  rArrow,
  rParen,
  sameSiteIdentity,
  d.missingTag(),
  Derived.staticCall(),
  obj.f(),
]
