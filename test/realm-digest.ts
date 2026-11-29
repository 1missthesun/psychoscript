import { Code } from "../src/code.js"
import { Interpreter } from "../src/runtime/interpreter.js"
import { Source } from "../src/runtime/source.js"
import { Vm } from "../src/vm.js"

/**
 * Everything a runtime's built-ins hold, written out: every object reachable from the intrinsics, the prelude and the
 * protector, with every field, Map and Set entry and array item, objects named by the order the walk meets them. Two
 * runtimes give the same digest when their built-ins can't be told apart. Host closures, compiled code and sources are
 * shared or immutable and are named, not walked; the runtime and its VM, which hold the run, are not walked.
 */
export const realmDigest = (ctx: Interpreter<unknown>): ReadonlyArray<string> => {
  const ids = new Map<object, number>()
  const queue: Array<object> = []
  const ref = (value: unknown): string => {
    if (value === null || value === undefined) return String(value)
    if (typeof value === "string") return JSON.stringify(value)
    if (typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") return `${typeof value}:${String(value)}`
    if (typeof value === "symbol") return `symbol:${String(value.description)}`
    if (typeof value === "function") return `function:${value.name}`
    if (value instanceof Code) return `code:${value.source.id}:${value.index}:${value.name}`
    if (value instanceof Source) return `source:${value.id}`
    if (value instanceof Interpreter) return value === ctx ? "ctx" : "another ctx"
    if (value instanceof Vm) return "vm"
    const object = value as object
    let id = ids.get(object)
    if (id === undefined) {
      id = ids.size
      ids.set(object, id)
      queue.push(object)
    }
    return `#${id}`
  }
  for (const root of [ctx.builtins, ctx.prelude, ctx.protector, ctx.intrinsics.values]) ref(root)
  const lines: Array<string> = []
  for (let at = 0; at < queue.length; at++) {
    const object = queue[at]!
    const parts: Array<string> = [`#${at} ${object.constructor?.name ?? "null"}`]
    if (object instanceof Map) for (const [key, value] of object) parts.push(`${ref(key)}=>${ref(value)}`)
    else if (object instanceof Set) for (const value of object) parts.push(ref(value))
    else if (Array.isArray(object)) {
      parts.push(`length=${object.length}`)
      for (let index = 0; index < object.length; index++) parts.push(index in object ? ref(object[index]) : "hole")
    } else if (ArrayBuffer.isView(object)) parts.push(`bytes=${Array.from(object as Uint8Array).join(",")}`)
    else {
      const proto = Object.getPrototypeOf(object)
      if (proto !== Object.prototype && proto !== null && Object.getPrototypeOf(proto) === null) parts.push("odd prototype")
      for (const key of Reflect.ownKeys(object)) {
        const descriptor = Object.getOwnPropertyDescriptor(object, key)!
        parts.push(`${String(key)}:${"value" in descriptor ? ref(descriptor.value) : "accessor"}`)
      }
    }
    lines.push(parts.join(" "))
  }
  return lines
}

/** The first line two digests differ on, or undefined when they are the same. */
export const digestDifference = (a: ReadonlyArray<string>, b: ReadonlyArray<string>): string | undefined => {
  for (let at = 0; at < Math.max(a.length, b.length); at++) {
    if (a[at] !== b[at]) return `line ${at}:\n  ${a[at] ?? "(none)"}\n  ${b[at] ?? "(none)"}`
  }
  return undefined
}
