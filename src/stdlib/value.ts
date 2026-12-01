import { fn } from "../runtime/native.js"
import { coerceToNumber, coerceToString, type Native, Obj, type Value } from "../runtime/objects.js"
import type { Interpreter } from "../runtime/interpreter.js"
import { conversions, withPrimitives } from "../runtime/callback.js"

export type Coercion = "Number" | "String" | "Boolean" | "parseInt" | "parseFloat" | "isFinite" | "isNaN"

export const coerce = <R>(ctx: Interpreter<R>, name: Coercion, args: Array<Value>) => {
  // Native: Number() is 0 and String() is "", unlike their undefined-argument forms; the
  // other coercers match native through the undefined-argument path below.
  if (args.length === 0) {
    if (name === "Number") return 0
    if (name === "String") return ""
  }
  const raw = args[0]
  if (name === "Boolean") return Boolean(raw)
  if (name === "parseInt") {
    const radix = args[1]
    if (!(raw instanceof Obj) && !(radix instanceof Obj)) {
      conversions.count++
      return parseInt(coerceToString(raw), coerceToNumber(radix))
    }
    return withPrimitives(["string", "number"], [raw, radix], ([text, radix]) =>
      parseInt(coerceToString(text), coerceToNumber(radix)),
    )
  }
  if (!(raw instanceof Obj)) {
    conversions.count++
    if (name === "Number") return typeof raw === "bigint" ? Number(raw) : coerceToNumber(raw)
    if (name === "isFinite") return Number.isFinite(coerceToNumber(raw))
    if (name === "isNaN") return Number.isNaN(coerceToNumber(raw))
    if (name === "parseFloat") return parseFloat(coerceToString(raw))
    return coerceToString(raw)
  }
  return withPrimitives(name === "String" || name === "parseFloat" ? "string" : "number", [raw], ([value]) => {
    if (name === "Number") return typeof value === "bigint" ? Number(value) : coerceToNumber(value)
    if (name === "isFinite") return Number.isFinite(coerceToNumber(value))
    if (name === "isNaN") return Number.isNaN(coerceToNumber(value))
    if (name === "parseFloat") return parseFloat(coerceToString(value))
    return coerceToString(value)
  })
}

/** A global coercion function such as `Number` or `parseInt`. */
export const coercion = <R>(ctx: Interpreter<R>, name: Coercion, length = 1): Native =>
  fn(ctx.builtins, name, length, (_, args) => coerce(ctx, name, args))
