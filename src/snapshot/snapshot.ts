import type { Interpreter } from "../runtime/interpreter.js"
import { MAX_VALUE_DEPTH_LIMIT } from "../runtime/limits.js"
import { type Encoded, type Json, type Record, SnapshotError } from "./codec.js"

export { SnapshotError }

/** A snapshot as bytes: UTF-8 JSON. */
export const toBytes = (snapshot: Snapshot): Uint8Array =>
  new TextEncoder().encode(
    nestedPast(snapshot.header.metadata, DEEP_METADATA) ? stringifyDeep(snapshot) : JSON.stringify(snapshot),
  )

// The run's metadata is the host's, and may nest deeper than `JSON.stringify` recurses (and it slows down that deep):
// a state holding such metadata is written without recursing. `JSON.parse` reads any depth.
const DEEP_METADATA = 1_000

// Whether data nests more than `levels` deep, looking no deeper.
const nestedPast = (value: unknown, levels: number): boolean =>
  typeof value === "object" &&
  value !== null &&
  (levels === 0 || Object.values(value).some((item) => nestedPast(item, levels - 1)))

// `JSON.stringify`'s text, walking arrays and plain objects with a stack of its own; anything else is written by
// `JSON.stringify`.
const stringifyDeep = (root: object): string => {
  const out: Array<string> = []
  const open: Array<{ readonly value: object; readonly keys?: ReadonlyArray<string>; at: number; wrote: boolean }> = []
  const seen = new Set<object>()
  const enter = (value: object) => {
    if (seen.has(value)) throw new TypeError("JSON.stringify cannot serialize cyclic structures.")
    seen.add(value)
    const keys = Array.isArray(value) ? undefined : Object.keys(value)
    out.push(keys === undefined ? "[" : "{")
    open.push({ value, keys, at: 0, wrote: false })
  }
  enter(root)
  while (open.length > 0) {
    const top = open[open.length - 1]!
    const { value, keys } = top
    if (top.at === (keys ?? (value as ReadonlyArray<unknown>)).length) {
      out.push(keys === undefined ? "]" : "}")
      open.pop()
      seen.delete(value)
      continue
    }
    const key = keys?.[top.at]
    const item = (value as { readonly [key: string | number]: unknown })[key ?? top.at]
    top.at++
    const inner = walked(item)
    const text = inner ? undefined : JSON.stringify(item)
    // A member with no JSON is left out of an object, and `null` in an array.
    if (key !== undefined && !inner && text === undefined) continue
    if (top.wrote) out.push(",")
    top.wrote = true
    if (key !== undefined) out.push(JSON.stringify(key), ":")
    if (inner) enter(item)
    else out.push(text ?? "null")
  }
  return out.join("")
}

const walked = (value: unknown): value is object => {
  if (typeof value !== "object" || value === null || typeof (value as { toJSON?: unknown }).toJSON === "function")
    return false
  const proto = Object.getPrototypeOf(value)
  return Array.isArray(value) || proto === Object.prototype || proto === null
}

/** Reads bytes `toBytes` wrote; `restore` checks what they hold. */
export const fromBytes = (bytes: Uint8Array): unknown => {
  try {
    return JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes))
  } catch (error) {
    throw new SnapshotError(`Invalid snapshot: the bytes are not UTF-8 JSON (${String(error)}).`)
  }
}

/** The snapshot format this build writes and reads (see `src/snapshot.ts`). */
export const FORMAT = 5

/**
 * A suspended run's whole state as JSON: a header that says which build and sources it belongs to and what budget it
 * has used, and the graph of records (see codec.ts) rooted at the VM, the interpreter, and the global scope, then
 * every built-in or host global the run changed.
 */
export type Snapshot = {
  readonly format: typeof FORMAT
  readonly header: Header
  readonly roots: ReadonlyArray<Encoded>
  readonly records: ReadonlyArray<Record>
  readonly strings?: ReadonlyArray<string>
}

export type Header = {
  /** The build that wrote it: a hash of the format, the opcodes, the prelude's bytecode, codecs, and built-ins. */
  readonly build: string
  /**
   * A hash of the host's globals (their names, the namespaces among them, and the host functions with `snapshot`
   * hooks), which the restoring runtime must have too.
   */
  readonly hosts: string
  readonly runId: string
  /** The program texts, re-parsed and recompiled on restore, and checked against their hashes and bytecode hashes. */
  readonly sources: ReadonlyArray<{
    readonly id: string
    readonly code: string
    readonly hash: string
    readonly bytecode: string
    /** Present and `true` when this source was compiled in erasable TypeScript mode; omitted for plain JS. */
    readonly typescript?: boolean
    /** Outer top-level bindings referenced when this session cell compiled; absent for single-run snapshots. */
    readonly outer?: ReadonlyArray<readonly [string, "var" | "let" | "const" | "function" | "class"]>
  }>
  readonly limits: {
    readonly timeoutMs: number | null
    readonly maxOutputBytes: number | null
    /** Absent when the run has the default depth. */
    readonly maxValueDepth?: number
  }
  /** What the run has used so far, across every resume: active milliseconds. */
  readonly budget: { readonly activeMs: number }
  /** The host's own state for the run (`run.metadata`), given back on resume. */
  readonly metadata: Json
  /**
   * The runtime's `globalObject` when it had one: its name and `undeclaredAssignment`, which a restoring runtime takes
   * when it has none and must match when it has one.
   */
  readonly globalObject?: { readonly name: string; readonly undeclaredAssignment: "throw" | "create" }
  /** Present only on session snapshots (`runtime.experimental.session`). */
  readonly session?: {
    readonly nextSource: number
    /** Present when the snapshot holds a suspended in-flight session cell. */
    readonly suspended?: true
    /** The run ids of the suspended cells, on a suspended session snapshot. */
    readonly runIds?: ReadonlyArray<string>
    /** Every `SessionStore` key the snapshot references, so a host can keep those blobs without reading the records. */
    readonly storeKeys?: ReadonlyArray<string>
  }
}

export type SnapshotHeader = Header

export const hostsId = (ctx: Interpreter<unknown>): string =>
  hash([...ctx.intrinsics.hosts(), ...(ctx.hosts?.shape ?? [])].join("\n"))

// --- Validation ---

const fail = (message: string): never => {
  throw new SnapshotError(`Invalid snapshot: ${message}`)
}

const object = (value: unknown, what: string): { readonly [key: string]: unknown } =>
  typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as { readonly [key: string]: unknown })
    : fail(`${what} is not an object.`)

const array = (value: unknown, what: string): ReadonlyArray<unknown> =>
  Array.isArray(value) ? value : fail(`${what} is not a list.`)

const string = (value: unknown, what: string): string =>
  typeof value === "string" ? value : fail(`${what} is not text.`)

const boolean = (value: unknown, what: string): boolean =>
  typeof value === "boolean" ? value : fail(`${what} is not a boolean.`)

const number = (value: unknown, what: string): number =>
  typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : fail(`${what} is not a number.`)

const json = (value: unknown, what: string): Json => {
  if (value === undefined) fail(`${what} is missing.`)
  return value as Json
}

const limit = (value: unknown, what: string): number | null => (value === null ? null : number(value, what))

// A saved depth is checked as `Runtime.make` checks it: past the bound, the copies could run out of stack.
const depth = (value: unknown): number =>
  Number.isSafeInteger(value) && (value as number) >= 1 && (value as number) <= MAX_VALUE_DEPTH_LIMIT
    ? (value as number)
    : fail(`the value depth ${String(value)} is not an integer from 1 to ${MAX_VALUE_DEPTH_LIMIT}.`)

/** A saved state's header, checked in full, before anything is restored. */
export const header = (saved: unknown): Header => validate(saved).header

const BINDING_KINDS = new Set(["var", "let", "const", "function", "class"])

const bindingKind = (value: unknown): "var" | "let" | "const" | "function" | "class" =>
  typeof value === "string" && BINDING_KINDS.has(value)
    ? (value as "var" | "let" | "const" | "function" | "class")
    : fail(`unknown binding kind ${String(value)}.`)

const nonNegativeInt = (value: unknown, what: string): number =>
  Number.isSafeInteger(value) && (value as number) >= 0 ? (value as number) : fail(`${what} is not a non-negative integer.`)

const outerBindings = (value: unknown): ReadonlyArray<readonly [string, "var" | "let" | "const" | "function" | "class"]> =>
  array(value, "a source's outer bindings").map((entry) => {
    const pair = array(entry, "an outer binding")
    if (pair.length !== 2) fail("an outer binding must be a [name, kind] pair.")
    return [string(pair[0], "an outer binding name"), bindingKind(pair[1])] as const
  })

// The header is checked in full; records are checked as they are decoded.
export const validate = (saved: unknown): Snapshot => {
  const root = object(saved, "the snapshot")
  if (root.format !== FORMAT) fail(`format ${String(root.format)} is not ${FORMAT}.`)
  const header = object(root.header, "the header")
  const limits = object(header.limits, "the limits")
  const budget = object(header.budget, "the budget")
  const session =
    header.session === undefined
      ? undefined
      : (() => {
          const raw = object(header.session, "the session header")
          if (raw.suspended !== undefined && raw.suspended !== true) fail("session.suspended must be true when present.")
          return {
            nextSource: nonNegativeInt(raw.nextSource, "session.nextSource"),
            ...(raw.suspended === true ? { suspended: true as const } : {}),
          }
        })()
  const globalObject =
    header.globalObject === undefined
      ? undefined
      : (() => {
          const raw = object(header.globalObject, "the global object")
          const name = string(raw.name, "globalObject.name")
          if (!/^[A-Za-z_$][\w$]*$/.test(name)) fail("globalObject.name is not an identifier.")
          if (raw.undeclaredAssignment !== "throw" && raw.undeclaredAssignment !== "create") {
            fail('globalObject.undeclaredAssignment is not "throw" or "create".')
          }
          return { name, undeclaredAssignment: raw.undeclaredAssignment as "throw" | "create" }
        })()
  const checked: Header = {
    build: string(header.build, "the build"),
    hosts: string(header.hosts, "the host globals"),
    runId: string(header.runId, "the run id"),
    sources: array(header.sources, "the sources").map((item) => {
      const source = object(item, "a source")
      if (session !== undefined && source.outer === undefined) fail("a session source is missing outer bindings.")
      return {
        id: string(source.id, "a source id"),
        code: string(source.code, "a source"),
        hash: string(source.hash, "a source hash"),
        bytecode: string(source.bytecode, "a bytecode hash"),
        ...(source.typescript === undefined ? {} : { typescript: boolean(source.typescript, "a source typescript flag") }),
        ...(source.outer === undefined ? {} : { outer: outerBindings(source.outer) }),
      }
    }),
    limits: {
      timeoutMs: limit(limits.timeoutMs, "timeoutMs"),
      maxOutputBytes: limit(limits.maxOutputBytes, "maxOutputBytes"),
      ...(limits.maxValueDepth === undefined ? {} : { maxValueDepth: depth(limits.maxValueDepth) }),
    },
    budget: { activeMs: number(budget.activeMs, "the active time") },
    metadata: json(header.metadata, "the metadata"),
    ...(globalObject === undefined ? {} : { globalObject }),
    ...(session === undefined ? {} : { session }),
  }
  const roots = array(root.roots, "the roots")
  if (roots.length < (session === undefined ? 3 : session.suspended ? 6 : 5)) fail("there are too few roots.")
  const strings =
    root.strings === undefined
      ? undefined
      : array(root.strings, "the string table").map((item) => string(item, "an interned string"))
  return {
    format: FORMAT,
    header: checked,
    roots: roots as ReadonlyArray<Encoded>,
    records: array(root.records, "the records") as ReadonlyArray<Record>,
    ...(strings === undefined ? {} : { strings }),
  }
}

// --- Helpers ---

// FNV-1a over UTF-16 code units, twice with different offsets: a fingerprint, not a security check.
export const hash = (text: string): string => {
  let a = 0x811c9dc5
  let b = 0x01000193 ^ 0x9e3779b9
  for (let at = 0; at < text.length; at++) {
    const code = text.charCodeAt(at)
    a = Math.imul(a ^ code, 0x01000193)
    b = Math.imul(b ^ code, 0x01000193) ^ (b >>> 13)
  }
  return (a >>> 0).toString(16).padStart(8, "0") + (b >>> 0).toString(16).padStart(8, "0")
}
