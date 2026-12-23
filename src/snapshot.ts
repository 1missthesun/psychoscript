import type { Interruption } from "./runtime/signals.js"
import { staticNames, unchanged } from "./runtime/intrinsic-names.js"
import { AbortSignalObj, Arr, ClassInfo, Fn, Native, Obj } from "./runtime/objects.js"
import { nodeId, type Source } from "./runtime/source.js"
import { type ClassSpec, codecShape, decode, encode, type Json, SnapshotError, walkGraph } from "./snapshot/codec.js"
import { FORMAT, type Header, hash, hostsId, type Snapshot, validate } from "./snapshot/snapshot.js"

const utf8Encoder = new TextEncoder()
const utf8Decoder = new TextDecoder("utf-8", { fatal: true })
import { AsyncFromSyncCloseTarget, FinallyTarget, VmScheduler } from "./async.js"
import { Code, hashOf } from "./code.js"
import { COMPILER_VERSION, compileCell, compileSource } from "./compiler/compile.js"
import type { CellBindingKind } from "./compiler/scope.js"
import { HostCalls } from "./host.js"
import { Resolving } from "./scheduler.js"
import { getInternalPrelude } from "./prelude/internal.js"
import { compiledPrelude } from "./prelude/prelude.js"
import { Cell, CodeFlags, EMPTY_CELLS, HOLE, Op, UnloadedCell } from "./opcodes.js"
import { CustomIter, Frame, Mode, Vm, VmInternalFn } from "./vm.js"

// Snapshots of the bytecode VM: the generic graph codec, plus records for the VM's own classes.
//
// - **Code is never saved.** A function's code is `["x", ["code", source, index]]`; restore recompiles every saved
//   source eagerly and refuses one whose bytecode hash differs from the saved one, so a pc always means the same
//   instruction. The prelude and the VM's internal helpers are named by the build id, which hashes their bytecode.
// - **A frame** saves its registers up to `sp` (locals, then the live operand stack), its function, pc, mode and the
//   promise or generator it settles. Restore checks it against its code before anything runs (§6.5).
// - **The VM's internal callables** (`$` intrinsics, internal helpers) are named, never copied.
// - New VM state must be listed in the `Vm` spec: an unknown own field is a codec gap, so nothing is silently dropped.

export type BindingSummary = {
  readonly type: string
  readonly sizeHint: number
  readonly preview: string
}

export type SavedCellBinding = {
  kind: CellBindingKind
  readonly cell: Cell
  readonly cellId: string
  lastCell: number
  /** As of the last save (`Cell.used` has later uses); absent in snapshots made before it was saved. */
  lastUsedCell?: number
  summary?: BindingSummary
  /**
   * While the binding holding the global object is unloaded, the object's own string keys, so a lookup of a name it
   * doesn't have needn't load it. Absent in snapshots made before it was saved, and on every other binding.
   */
  globalKeys?: ReadonlyArray<string>
}

export type SavedCellSource = {
  readonly id: string
  readonly code: string
  readonly textHash: string
  readonly outer: ReadonlyArray<readonly [string, CellBindingKind]>
  readonly typescript?: true
}

export type CaptureOptions = {
  readonly limits?: Header["limits"]
  /** Active milliseconds used so far, across every resume. */
  readonly activeMs?: number
  /** The run's `run.metadata`. */
  readonly metadata?: Json
  /** Throw on the first value with no data form, instead of reporting it in `lost`. */
  readonly strict: boolean
  /** Extra roots and cell source metadata for a session snapshot (idle, or suspended when `pending` is set). */
  readonly session?: {
    readonly bindings: Map<string, SavedCellBinding>
    readonly orphans: Map<string, Map<CellBindingKind, Cell>>
    readonly sources: ReadonlyMap<string, SavedCellSource>
    readonly nextSource: number
    readonly pending?: Map<string, unknown>
    /** The run ids of the cells in `pending`, written to the header. */
    readonly runIds?: ReadonlyArray<string>
  }
}

export type RestoreOptions = {
  /** Parses a saved program source (cached by text for single-run snapshots). */
  readonly parse: (code: string, id: string, typescript?: boolean) => Source
  readonly interruption: () => Interruption
  /** Target maps filled in place when restoring a session snapshot. */
  readonly session?: {
    readonly bindings: Map<string, SavedCellBinding>
    readonly orphans: Map<string, Map<CellBindingKind, Cell>>
    readonly hasStore: boolean
    readonly pending?: Map<string, unknown>
    readonly allowSuspended?: boolean
  }
}

let specs: ReadonlyArray<ClassSpec> | undefined

// Built on first use: this module and vm.ts import each other, so the classes aren't there at load time.
const vmSpecs = (): ReadonlyArray<ClassSpec> =>
  (specs ??= [
    {
      name: "Vm",
      ctor: Vm,
      anchor: "vm",
      fields: [
        "frames",
        "templates",
        "scheduler",
        "hosts",
        "timers",
        "timerNow",
        "turn",
        "depth",
        "sliced",
        "outcome",
        "activeTag",
        "cellOutcomes",
      ],
      skip: ["ctx", "pool", "sourceCodes", "intrinsics", "fuel", "sliceStart", "tripEvery", "redo", "valueDepth", "markFunctions", "globalObject", "globalCell", "sessionCells", "unloadedCount", "fault", "onTagChange", "cellTdzOwner", "currentCell"],
      reset: restoreStack,
    },
    {
      name: "VmScheduler",
      ctor: VmScheduler,
      anchor: "scheduler",
      fields: ["intrinsicThen", "parked", "queue", "head", "pending", "nextID", "unhandled", "unhandledTags", "reported"],
      skip: ["vm"],
    },
    {
      name: "HostCalls",
      ctor: HostCalls,
      anchor: "hosts",
      fields: ["runId", "cellRunIds", "cellNextIds", "queued", "running", "inbox", "nextID", "blocked", "input"],
      skip: ["ctx", "promises"],
    },
    {
      name: "Frame",
      ctor: Frame,
      fields: ["fn", "code", "pc", "sp", "regs", "thisValue", "args", "mode", "target", "answer", "origin", "counted"],
      skip: ["cells"],
      view: (frame: Frame) => [
        frame.fn,
        frame.code,
        frame.pc,
        frame.sp,
        frame.regs.slice(0, frame.sp),
        frame.thisValue,
        frame.args,
        frame.mode,
        frame.target,
        frame.answer,
        frame.origin,
        frame.counted,
      ],
      reset: restoreFrame,
    },
    {
      name: "Fn",
      ctor: Fn,
      fields: ["code", "cells", "home", "klass"],
      skip: ["length"],
      obj: true,
      constants: { tag: "Function" },
      reset: restoreFn,
    },
    { name: "ClassInfo", ctor: ClassInfo, fields: ["derived", "fields", "errorBase"] },
    { name: "VmInternalFn", ctor: VmInternalFn, fields: ["code", "boundArgs"] },
    { name: "FinallyTarget", ctor: FinallyTarget, fields: ["vm", "made", "site", "outcome"] },
    { name: "AsyncFromSyncCloseTarget", ctor: AsyncFromSyncCloseTarget, fields: ["made", "reason"] },
    {
      name: "Cell",
      ctor: Cell,
      fields: ["v"],
      skip: ["used"],
      reset: (cell: Cell) => {
        cell.used = 0
      },
    },
    { name: "CustomIter", ctor: CustomIter, fields: ["done", "rawGen", "iterator", "next"] },
  ])

/**
 * For tests: the frames a saved state holds (the job stack, parked awaits, suspended generators), each as its
 * function's name or the internal helper it runs, with " (redo)" for a getter an iterator op is running (`Mode.REDO`).
 * It reads the Frame and Fn records as `vmSpecs` writes them, so it changes with the format.
 */
export const savedFrames = (snapshot: Snapshot): Array<string> => {
  const fields = vmSpecs().find((spec) => spec.name === "Frame")!.fields
  const records = snapshot.records as ReadonlyArray<
    { t?: string; f?: ReadonlyArray<unknown>; o?: ReadonlyArray<unknown> } | undefined
  >
  const strings = snapshot.strings
  const resolveStr = (v: unknown): unknown =>
    typeof v === "number" ? strings?.[v] : Array.isArray(v) && v[0] === "$" ? strings?.[v[1] as number] : v
  return records.flatMap((record) => {
    if (record?.t !== "Frame") return []
    const fn = record.f![fields.indexOf("fn")]
    const redo = record.f![fields.indexOf("mode")] === Mode.REDO ? " (redo)" : ""
    if (Array.isArray(fn) && fn[0] === "r") {
      const props = records[fn[1] as number]!.o!
      let name: unknown
      for (let i = 0; i < props.length; i += 3) {
        if (resolveStr(props[i]) === "name") {
          name = resolveStr(props[i + 1])
          break
        }
      }
      return [`${String(name)}${redo}`]
    }
    const [, source, index] = (record.f![fields.indexOf("code")] as [string, [string, string, number]])[1]
    const codes = source === "@vm-internal" ? getInternalPrelude().codes : compiledPrelude().codes
    return [`${codes[index]!.name}${redo}`]
  })
}

let build: string | undefined

/**
 * The VM build a snapshot belongs to: a hash of what restoring one depends on, the format, the opcode table, the frame
 * modes, the compiler version, the prelude's and the internal helpers' bytecode, the static intrinsic names, and the
 * codec's shape. It leaves out the package version, so a release that changes none of them reads the last one's
 * snapshots. A change to how the codec writes records that the shape doesn't show needs a `FORMAT` bump. A runtime
 * must have been made first (the intrinsic names come from it).
 */
export const buildId = (): string =>
  (build ??= hash(
    [
      FORMAT,
      JSON.stringify(Object.entries(Op)),
      JSON.stringify(Object.entries(Mode)),
      COMPILER_VERSION,
      hashOf(compiledPrelude().codes),
      hashOf(getInternalPrelude().codes),
      staticNames().join("\n"),
      codecShape(vmSpecs()),
    ].join("\n"),
  ))

/** Saves a VM's state as it is now, with every built-in or host global the run changed. Changes nothing. */
export const captureVm = (
  vm: Vm,
  options: CaptureOptions,
): {
  readonly snapshot: Snapshot
  readonly lost: ReadonlyArray<string>
  /** The labels of the live host values the state reaches (`HostBridge.blocksSuspend`), which a suspend must not save. */
  readonly blocking: ReadonlyArray<string>
} => {
  vm.compact()
  const ctx = vm.ctx
  const lost: Array<string> = []
  const blocking: Array<string> = []
  const names = ctx.intrinsics
  const programs = [...ctx.sources.values()]
  const session = options.session
  const sources = sourcesOf(vm)
  const anchors = new Map<object, string>(anchorsOf(vm))
  if (session !== undefined) {
    anchors.set(session.bindings, "session.bindings")
    anchors.set(session.orphans, "session.orphans")
    if (session.pending !== undefined) anchors.set(session.pending, "session.pending")
  }
  const usedSources = session === undefined ? undefined : new Set<string>()
  const seenUnloaded = session === undefined ? undefined : new Set<string>()
  const internals = new Map<unknown, string>()
  for (const [name, value] of vm.intrinsics) if (!(value instanceof Obj)) internals.set(value, name)
  const roots =
    session === undefined
      ? [vm, ctx, ctx.globalScope, ...names.changed()]
      : session.pending === undefined
        ? [vm, ctx, ctx.globalScope, session.bindings, session.orphans, ...names.changed()]
        : [vm, ctx, ctx.globalScope, session.bindings, session.orphans, session.pending, ...names.changed()]
  const encoded = encode(roots, {
    nameOf: (value) => names.nameOf(value),
    unchanged,
    anchorOf: (value) => anchors.get(value),
    nodeId: (node) => {
      const id = nodeId(node)
      if (id === undefined || sources.get(id.source)?.nodes[id.index] !== node) return undefined
      usedSources?.add(id.source)
      return [id.source, id.index]
    },
    lost,
    blocking,
    strict: options.strict,
    hosts: ctx.hosts,
    specs: vmSpecs(),
    external: (value): Json | undefined => {
      if (value === HOLE) return "hole"
      if (value instanceof UnloadedCell) {
        if (session === undefined) invalid("unexpected unloaded cell outside a session snapshot.")
        if (seenUnloaded!.has(value.key)) return ["session.unloaded", value.key]
        seenUnloaded!.add(value.key)
        return ["session.unloaded", value.key, [...value.names]]
      }
      if (typeof value === "symbol" || value instanceof Obj) return undefined
      const internal = internals.get(value)
      if (internal !== undefined) return ["intrinsic", internal]
      const ref = codeRef(vm, value)
      if (ref !== undefined && usedSources !== undefined) usedSources.add((value as Code).source.id)
      return ref
    },
  })
  const headerSources =
    session === undefined
      ? programs.map((source) => ({
          id: source.id,
          code: source.code,
          hash: hash(source.code),
          bytecode: vm.sourceCodes.get(source.id)![0]!.source.hash,
          ...(source.typescript ? { typescript: true } : {}),
        }))
      : [...session.sources.values()]
          .filter((source) => usedSources!.has(source.id))
          .map((source) => ({
            id: source.id,
            code: source.code,
            hash: source.textHash,
            bytecode: vm.sourceCodes.get(source.id)![0]!.source.hash,
            ...(source.typescript ? { typescript: true } : {}),
            outer: source.outer,
          }))
  const snapshot: Snapshot = {
    format: FORMAT,
    header: {
      build: buildId(),
      hosts: hostsId(ctx),
      runId: vm.hosts.runId,
      sources: headerSources,
      limits: options.limits ?? { timeoutMs: null, maxOutputBytes: null },
      budget: { activeMs: options.activeMs ?? 0 },
      metadata: options.metadata ?? null,
      ...(vm.globalObject === undefined
        ? {}
        : {
            globalObject: {
              name: vm.globalObject.name,
              undeclaredAssignment: vm.globalObject.create ? ("create" as const) : ("throw" as const),
            },
          }),
      ...(session === undefined
        ? {}
        : {
            session: {
              nextSource: session.nextSource,
              ...(session.pending === undefined ? {} : { suspended: true as const, runIds: session.runIds ?? [] }),
              storeKeys: [...seenUnloaded!],
            },
          }),
    },
    roots: encoded.roots,
    records: encoded.records,
    ...(encoded.strings === undefined ? {} : { strings: encoded.strings }),
  }
  return { snapshot, lost, blocking }
}

/**
 * Restores a saved state into `vm`, a fresh one made for a new runtime with no bindings, after checking the snapshot
 * belongs to this build, its own sources and their bytecode. Single-run and suspended-session resumes also require an
 * identical `hostsId`; idle session restores resolve only referenced host globals by name during decode.
 */
export const restoreVm = (vm: Vm, saved: unknown, options: RestoreOptions): Snapshot => {
  const snapshot = validate(saved)
  const header = snapshot.header
  const ctx = vm.ctx
  const expected = buildId()
  if (snapshot.format !== FORMAT || header.build !== expected) {
    throw new SnapshotError(
      `This state was saved by another psychoscript build (${header.build}); this runtime is ${expected}, so it can't resume it.`,
    )
  }
  const session = options.session
  if (session === undefined && header.session !== undefined) {
    throw new SnapshotError(
      header.session.suspended
        ? "This state is a suspended session cell; resume it with runtime.experimental.resume()."
        : "This state is a session snapshot; restore it with runtime.experimental.restore().",
    )
  }
  if (session !== undefined && header.session === undefined) {
    throw new SnapshotError("This state is a suspended run; resume it with runtime.resume().")
  }
  if (session !== undefined && header.session !== undefined) {
    const isSuspended = header.session.suspended === true
    if (isSuspended && !session.allowSuspended) {
      throw new SnapshotError("This session snapshot has a suspended cell; resume it with runtime.experimental.resume().")
    }
    if (!isSuspended && session.allowSuspended) {
      throw new SnapshotError("This session snapshot is idle; restore it with runtime.experimental.restore().")
    }
  }
  if ((session === undefined || session.allowSuspended === true) && header.hosts !== hostsId(ctx)) {
    throw new SnapshotError("This state was saved by a runtime with other host globals; resume it with the same ones.")
  }
  for (const source of header.sources) {
    if (hash(source.code) !== source.hash) throw new SnapshotError(`Source ${source.id} does not match its hash.`)
    const parsed = options.parse(source.code, source.id, source.typescript)
    if (parsed.id !== source.id || vm.sourceCodes.has(source.id)) {
      throw new SnapshotError(`Source ${source.id} is not a program source.`)
    }
    const codes =
      session === undefined
        ? compileSource(parsed)
        : compileCell(parsed, new Map(source.outer!.map(([name, kind]) => [name, { kind }]))).codes
    if (codes[0]!.source.hash !== source.bytecode) {
      throw new SnapshotError(`Source ${source.id} compiles to other bytecode in this build, so it can't resume.`)
    }
    ctx.sources.set(source.id, parsed)
    vm.sourceCodes.set(source.id, codes)
  }
  const sources = sourcesOf(vm)
  const anchors = new Map<string, object>(anchorsOf(vm).map(([object, name]) => [name, object]))
  const unloadedByKey = new Map<string, { readonly cell: UnloadedCell; defined: boolean }>()
  let decodedUnloadedRefs = 0
  if (session !== undefined) {
    anchors.set("session.bindings", session.bindings)
    anchors.set("session.orphans", session.orphans)
    if (session.pending !== undefined) anchors.set("session.pending", session.pending)
  }
  decode(snapshot, {
    named: (name) => ctx.intrinsics.valueOf(name),
    anchor: (name) => anchors.get(name),
    node: (source, index) => sources.get(source)?.nodes[index],
    interruption: options.interruption,
    hosts: ctx.hosts,
    specs: vmSpecs(),
    external: (data) => {
      if (data === "hole") return HOLE
      if (!Array.isArray(data)) return undefined
      if (data[0] === "intrinsic" && typeof data[1] === "string") {
        const value = vm.intrinsics.get(data[1])
        return value instanceof Obj ? undefined : value
      }
      if (data[0] === "code" && typeof data[1] === "string" && typeof data[2] === "number") {
        return vm.sourceCodes.get(data[1])?.[data[2]]
      }
      if (session !== undefined && data[0] === "session.unloaded" && typeof data[1] === "string" && data[1].length > 0) {
        const key = data[1]
        if (data.length === 2) {
          decodedUnloadedRefs++
          const existing = unloadedByKey.get(key)
          if (existing !== undefined) return existing.cell
          const placeholder = new UnloadedCell(key, [])
          unloadedByKey.set(key, { cell: placeholder, defined: false })
          return placeholder
        }
        if (
          data.length === 3 &&
          Array.isArray(data[2]) &&
          data[2].length > 0 &&
          data[2].every((item) => typeof item === "string")
        ) {
          const names = data[2] as ReadonlyArray<string>
          if (new Set(names).size !== names.length) invalid("duplicate names in unloaded cell metadata.")
          decodedUnloadedRefs++
          const existing = unloadedByKey.get(key)
          if (existing !== undefined) {
            if (existing.defined) {
              if (existing.cell.names.length !== names.length || existing.cell.names.some((n, i) => n !== names[i])) {
                invalid("conflicting unloaded cell metadata.")
              }
              return existing.cell
            }
            ;(existing.cell as { names: ReadonlyArray<string> }).names = names
            existing.defined = true
            return existing.cell
          }
          const created = new UnloadedCell(key, names)
          unloadedByKey.set(key, { cell: created, defined: true })
          return created
        }
      }
      return undefined
    },
  })
  if (session !== undefined) {
    const isSuspended = session.allowSuspended === true
    if (!isSuspended) {
      if (
        vm.frames.length > 0 ||
        vm.depth !== 0 ||
        vm.sliced ||
        vm.outcome !== undefined ||
        vm.activeTag !== undefined ||
        vm.cellOutcomes.size > 0 ||
        vm.scheduler.hasJobs ||
        vm.scheduler.parked.size > 0 ||
        vm.hosts.running.size > 0 ||
        vm.hosts.queued.length > 0 ||
        vm.hosts.inbox.length > 0 ||
        vm.hosts.blocked !== undefined ||
        vm.hosts.input !== undefined ||
        vm.timers.length > 0 ||
        vm.scheduler.reported.length > 0
      ) {
        invalid("session snapshot is not idle.")
      }
    }
    for (const entry of unloadedByKey.values()) {
      if (!entry.defined) invalid("missing unloaded cell metadata.")
    }
    const pendingInfo = isSuspended ? checkPendingCell(session.pending, session.bindings) : undefined
    const unloadedCount = checkSessionMaps(session.bindings, session.orphans, pendingInfo?.allowedHoles)
    if (decodedUnloadedRefs !== unloadedCount) invalid("unexpected unloaded cell reference outside session bindings.")
    const roots = isSuspended
      ? [vm, ctx, ctx.globalScope, session.pending, ...[...session.bindings.values()].map((b) => b.cell.v)]
      : [...session.bindings.values()].map((b) => b.cell.v)
    rejectSessionCellsInFrameRegs(
      snapshot.records,
      roots,
      session.bindings,
      session.orphans,
      pendingInfo?.programCells,
      pendingInfo?.extraSessionCells,
    )
    if (unloadedCount > 0 && !session.hasStore) {
      throw new SnapshotError(
        isSuspended
          ? "This session has unloaded bindings; pass a store to runtime.experimental.resume()."
          : "This session has unloaded bindings; pass a store to runtime.experimental.restore().",
      )
    }
    vm.unloadedCount = unloadedCount
  }
  return snapshot
}

const BINDING_KINDS = new Set<string>(["var", "let", "const", "function", "class"])

const isPosInt = (v: unknown): v is number => Number.isSafeInteger(v) && (v as number) >= 1
const isObj = (v: unknown): v is { readonly [key: string]: unknown } => typeof v === "object" && v !== null

const checkSavedBinding = (entry: unknown): SavedCellBinding => {
  if (
    !isObj(entry) ||
    !BINDING_KINDS.has(String(entry.kind)) ||
    !(entry.cell instanceof Cell) ||
    typeof entry.cellId !== "string" ||
    !Number.isSafeInteger(entry.lastCell) ||
    (entry.lastCell as number) < 0 ||
    (entry.lastUsedCell !== undefined &&
      (!Number.isSafeInteger(entry.lastUsedCell) || (entry.lastUsedCell as number) < 0))
  ) {
    return invalid("invalid session binding entry.")
  }
  if (entry.summary !== undefined) {
    if (
      !isObj(entry.summary) ||
      typeof entry.summary.type !== "string" ||
      typeof entry.summary.sizeHint !== "number" ||
      !Number.isFinite(entry.summary.sizeHint) ||
      entry.summary.sizeHint < 0 ||
      typeof entry.summary.preview !== "string"
    ) {
      return invalid("invalid session binding summary.")
    }
  }
  if (
    entry.globalKeys !== undefined &&
    (!Array.isArray(entry.globalKeys) || !entry.globalKeys.every((key) => typeof key === "string"))
  ) {
    return invalid("invalid session binding global keys.")
  }
  return entry as unknown as SavedCellBinding
}

const checkPendingCell = (
  pending: Map<string, unknown> | undefined,
  bindings: ReadonlyMap<string, SavedCellBinding>,
): {
  readonly allowedHoles: Set<Cell>
  readonly programCells: Map<number, ReadonlyArray<Cell>>
  readonly extraSessionCells: Set<object>
} => {
  if (pending === undefined) return invalid("suspended session snapshot is missing pending cell metadata.")
  if (!isPosInt(pending.get("nextTag"))) return invalid("invalid pending session tag counter.")
  const activeTag = pending.get("activeTag")
  if (activeTag !== undefined && !isPosInt(activeTag)) return invalid("invalid pending session active tag.")
  const cells = pending.get("cells")
  if (!Array.isArray(cells) || cells.length === 0) return invalid("suspended session snapshot has no pending cells.")
  const seenTags = new Set<number>()
  const allowedHoles = new Set<Cell>()
  const programCells = new Map<number, ReadonlyArray<Cell>>()
  const extraSessionCells = new Set<object>()
  const prevBindings: Array<SavedCellBinding> = []
  for (const entry of cells) {
    if (!isObj(entry)) return invalid("invalid pending session cell entry.")
    if (!isPosInt(entry.tag) || seenTags.has(entry.tag)) return invalid("invalid pending session cell tag.")
    seenTags.add(entry.tag)
    if (typeof entry.runId !== "string") return invalid("invalid pending session runId.")
    if (!Number.isSafeInteger(entry.currentCell) || (entry.currentCell as number) < 0) return invalid("invalid pending session cell id.")
    if (typeof entry.activeMs !== "number" || !Number.isFinite(entry.activeMs) || entry.activeMs < 0) return invalid("invalid pending session activeMs.")
    if (!Array.isArray(entry.logs) || entry.logs.some((line) => typeof line !== "string")) return invalid("invalid pending session logs.")
    if (!Array.isArray(entry.added)) return invalid("invalid pending session declarations.")
    for (const item of entry.added) {
      if (!isObj(item) || typeof item.name !== "string" || !bindings.has(item.name)) {
        return invalid("pending session declaration is missing from bindings.")
      }
      const binding = checkSavedBinding(item.binding)
      if (allowedHoles.has(binding.cell)) return invalid("duplicate pending session declaration cell.")
      allowedHoles.add(binding.cell)
      extraSessionCells.add(binding.cell)
      if (item.prev !== undefined) {
        const prev = checkSavedBinding(item.prev)
        if (prev.cell === binding.cell) return invalid("pending session previous binding matches new binding.")
        prevBindings.push(prev)
        extraSessionCells.add(prev.cell)
      }
    }
    if (!Array.isArray(entry.rekinded)) return invalid("invalid pending session rekinded list.")
    for (const item of entry.rekinded) {
      const key = isObj(item) ? item.prevUnloadedKey : undefined
      if (
        !isObj(item) ||
        typeof item.name !== "string" ||
        !bindings.has(item.name) ||
        !BINDING_KINDS.has(String(item.prevKind)) ||
        (key !== undefined && (typeof key !== "string" || key.length === 0))
      ) return invalid("invalid pending session rekinded entry.")
      extraSessionCells.add(checkSavedBinding(item.binding).cell)
    }
    if (!Array.isArray(entry.cells) || entry.cells.some((c) => !(c instanceof Cell))) {
      return invalid("invalid pending session cell upvalues.")
    }
    programCells.set(entry.tag, entry.cells as ReadonlyArray<Cell>)
    for (const c of entry.cells as ReadonlyArray<Cell>) extraSessionCells.add(c)
    if (!Array.isArray(entry.bindings)) return invalid("invalid pending session bindings.")
    for (const pair of entry.bindings) {
      if (!Array.isArray(pair) || pair.length !== 2 || typeof pair[0] !== "string" || !isObj(pair[1]) || !Object.hasOwn(pair[1], "value")) {
        return invalid("invalid pending session binding pair.")
      }
    }
  }
  for (const prev of prevBindings) {
    if (prev.cell.v === HOLE && !allowedHoles.has(prev.cell)) {
      return invalid("pending session previous binding is uninitialized.")
    }
    if (prev.cell.v instanceof UnloadedCell) {
      return invalid("pending session previous binding is unloaded.")
    }
  }
  if (activeTag !== undefined && !seenTags.has(activeTag)) return invalid("pending session active tag does not match a pending cell.")
  return { allowedHoles, programCells, extraSessionCells }
}

const rejectSessionCellsInFrameRegs = (
  records: ReadonlyArray<unknown>,
  roots: ReadonlyArray<unknown>,
  bindings: ReadonlyMap<string, SavedCellBinding>,
  orphans: ReadonlyMap<string, ReadonlyMap<CellBindingKind, Cell>>,
  programCells?: ReadonlyMap<number, ReadonlyArray<Cell>>,
  extraSessionCells?: ReadonlySet<object>,
): void => {
  const topCells = new Set<object>()
  for (const entry of bindings.values()) topCells.add(entry.cell)
  for (const map of orphans.values()) for (const cell of map.values()) topCells.add(cell)
  const forbidden = extraSessionCells === undefined ? topCells : new Set<object>([...topCells, ...extraSessionCells])
  if (forbidden.size === 0 && programCells === undefined) return
  // Only a frame has registers, and an idle state rarely saves one: don't walk the whole graph for nothing.
  if (!records.some((record) => (record as { readonly t: unknown }).t === "Frame")) return
  walkGraph(roots, {
    specs: vmSpecs(),
    enter: (item) => {
      if (typeof item === "symbol" || topCells.has(item)) return false
      if (item instanceof Frame) {
        if (programCells !== undefined && item.fn === null && item.mode === Mode.PROGRAM && item.code.upvalNames.length > 0) {
          const cells = typeof item.target === "number" ? programCells.get(item.target) : undefined
          if (cells === undefined || cells.length !== item.code.upvalNames.length) {
            return invalid("program frame cells do not match pending session cell.")
          }
          item.cells = cells
        }
        for (const reg of item.regs) {
          if (typeof reg === "object" && reg !== null && forbidden.has(reg)) {
            invalid("session cell cannot appear inside a frame register.")
          }
        }
      }
      return true
    },
  })
}

const checkSessionMaps = (
  bindings: Map<string, SavedCellBinding>,
  orphans: Map<string, Map<CellBindingKind, Cell>>,
  allowedHoles?: ReadonlySet<Cell>,
): number => {
  const checkedUnloaded = new Set<UnloadedCell>()
  let expectedUnloaded = 0
  let unloadedCount = 0
  const seenCells = new Set<Cell>()
  for (const [name, entry] of bindings) {
    if (typeof name !== "string" || name.length === 0 || name === "this") {
      invalid("invalid session binding entry.")
    }
    const checked = checkSavedBinding(entry)
    if (seenCells.has(checked.cell) || (checked.cell.v === HOLE && !allowedHoles?.has(checked.cell))) {
      invalid("invalid session binding entry.")
    }
    seenCells.add(checked.cell)
    if (entry.cell.v instanceof UnloadedCell) {
      const token = entry.cell.v
      if (!checkedUnloaded.has(token)) {
        checkedUnloaded.add(token)
        if (token.key.length === 0 || token.names.length === 0) invalid("unloaded cell does not list its binding.")
        for (const sibling of token.names) {
          const other = bindings.get(sibling)
          if (other === undefined || other.cell.v !== token) {
            invalid("unloaded cell group is incomplete.")
          }
        }
        expectedUnloaded += token.names.length
      }
      unloadedCount++
    }
  }
  if (unloadedCount !== expectedUnloaded) invalid("unloaded cell does not list its binding.")
  for (const [name, kinds] of orphans) {
    if (typeof name !== "string" || !(kinds instanceof Map)) invalid("invalid session orphan entry.")
    for (const [kind, cell] of kinds) {
      if (
        !BINDING_KINDS.has(kind) ||
        !(cell instanceof Cell) ||
        seenCells.has(cell) ||
        allowedHoles?.has(cell) ||
        cell.v !== HOLE
      ) {
        invalid("invalid session orphan cell.")
      }
      seenCells.add(cell)
    }
  }
  return unloadedCount
}

/**
 * Partitions requested loaded binding names into disjoint connected islands safe to unload independently.
 * Bindings sharing an object/symbol with any non-target loaded binding, global scope entry, or mutated built-in
 * are returned in `skipped`, and as groups in `pinned` with the non-target bindings that share them. Top-level
 * session `Cell`s are cut points so closures don't pin other bindings.
 */
export const planUnload = (
  vm: Vm,
  bindings: ReadonlyMap<string, SavedCellBinding>,
  orphans: ReadonlyMap<string, ReadonlyMap<CellBindingKind, Cell>>,
  requested: ReadonlyArray<string>,
): {
  readonly islands: Array<Array<string>>
  readonly skipped: Array<string>
  readonly pinned: Array<{ readonly names: Array<string>; readonly by: Set<string> }>
} => {
  const islands: Array<Array<string>> = []
  const skipped: Array<string> = []
  const objectTargets: Array<string> = []
  const targetSet = new Set<string>()

  for (const name of requested) {
    if (targetSet.has(name)) continue
    const entry = bindings.get(name)
    if (entry === undefined || entry.cell.v === HOLE || entry.cell.v instanceof UnloadedCell) continue
    targetSet.add(name)
    const v = entry.cell.v
    if (v === null || (typeof v !== "object" && typeof v !== "symbol")) {
      islands.push([name])
    } else {
      objectTargets.push(name)
    }
  }
  if (objectTargets.length === 0) return { islands, skipped, pinned: [] }

  const ctx = vm.ctx
  const names = ctx.intrinsics
  const topCells = new Set<object>()
  for (const entry of bindings.values()) topCells.add(entry.cell)
  for (const map of orphans.values()) for (const cell of map.values()) topCells.add(cell)
  const specs = vmSpecs()
  const changedBuiltins = new Set<object>(names.changed())
  const anchorObjects = new Set<object>(anchorsOf(vm).map(([object]) => object))
  const sources = sourcesOf(vm)

  const isStopped = (item: object | symbol, allowChangedRoot: boolean): boolean => {
    if (typeof item === "symbol") return item === HOLE
    if (item === EMPTY_CELLS || topCells.has(item)) return true
    if (item instanceof UnloadedCell || item instanceof Code) return true
    if (item instanceof Obj && names.nameOf(item) !== undefined) {
      return !(allowChangedRoot && changedBuiltins.has(item))
    }
    const node = nodeId(item as Parameters<typeof nodeId>[0])
    if (node !== undefined && sources.get(node.source)?.nodes[node.index] === item) return true
    return false
  }

  // What each pinned object is reachable from: a non-target binding's name, or undefined for everything else.
  const pinned = new Map<object | symbol, string | undefined>([...anchorObjects].map((object) => [object, undefined]))
  const pinnedRoots: Array<unknown> = [...changedBuiltins, ...vm.templates.values(), ...ctx.modules.values(), ...ctx.namespaces.values()]
  for (const global of ctx.globalScope.values()) pinnedRoots.push(global.value)
  walkGraph(pinnedRoots, {
    specs,
    hosts: ctx.hosts,
    enter: (item) => !anchorObjects.has(item as object) && !isStopped(item, true),
    visit: (item) => {
      if (!changedBuiltins.has(item as object)) pinned.set(item, undefined)
    },
  })
  for (const [name, entry] of bindings) {
    if (targetSet.has(name) || entry.cell.v === HOLE || entry.cell.v instanceof UnloadedCell) continue
    walkGraph([entry.cell.v], {
      specs,
      hosts: ctx.hosts,
      enter: (item) => !pinned.has(item) && !isStopped(item, false),
      visit: (item) => pinned.set(item, name),
    })
  }

  // Union-find across object targets that share any non-intrinsic object or unique symbol.
  const parent = new Map<string, string>(objectTargets.map((n) => [n, n]))
  const pinnedGroup = new Set<string>()
  const pinners = new Map<string, Set<string>>()
  const find = (x: string): string => {
    let cur = x
    while (parent.get(cur) !== cur) cur = parent.get(cur)!
    let walk = x
    while (walk !== cur) {
      const next = parent.get(walk)!
      parent.set(walk, cur)
      walk = next
    }
    return cur
  }
  const union = (a: string, b: string) => {
    const ra = find(a)
    const rb = find(b)
    if (ra === rb) return
    parent.set(rb, ra)
    if (pinnedGroup.has(rb)) pinnedGroup.add(ra)
  }

  const owner = new Map<object | symbol, string>()
  for (const name of objectTargets) {
    const root = bindings.get(name)!.cell.v
    walkGraph([root], {
      specs,
      hosts: ctx.hosts,
      enter: (item) => {
        if (anchorObjects.has(item as object)) {
          pinnedGroup.add(find(name))
          return false
        }
        // Keep unnamed host functions without a snapshot hook resident so unload() never degrades live handles.
        if (item instanceof Native && names.nameOf(item) === undefined && ctx.hosts?.origin(item) === undefined) {
          pinnedGroup.add(find(name))
          return false
        }
        if (isStopped(item, false)) return false
        if (pinned.has(item)) {
          pinnedGroup.add(find(name))
          const by = pinned.get(item)
          if (by !== undefined) pinners.set(name, (pinners.get(name) ?? new Set()).add(by))
          return false
        }
        const prev = owner.get(item)
        if (prev !== undefined) {
          union(prev, name)
          return false
        }
        return true
      },
      visit: (item) => {
        owner.set(item, name)
      },
    })
  }

  const groups = new Map<string, Array<string>>()
  const kept = new Map<string, { readonly names: Array<string>; readonly by: Set<string> }>()
  for (const name of objectTargets) {
    const root = find(name)
    if (pinnedGroup.has(root)) {
      skipped.push(name)
      const group = kept.get(root) ?? { names: [], by: new Set<string>() }
      group.names.push(name)
      for (const by of pinners.get(name) ?? []) group.by.add(by)
      kept.set(root, group)
      continue
    }
    const list = groups.get(root) ?? []
    list.push(name)
    groups.set(root, list)
  }
  for (const list of groups.values()) islands.push(list)
  return { islands, skipped, pinned: [...kept.values()] }
}

/** Returns every cell source id still reachable from currently loaded bindings or mutated built-ins. */
export const liveSourceIds = (
  vm: Vm,
  bindings: ReadonlyMap<string, SavedCellBinding>,
): Set<string> => {
  const ctx = vm.ctx
  const names = ctx.intrinsics
  const changedBuiltins = new Set<object>(names.changed())
  const anchorObjects = new Set<object>(anchorsOf(vm).map(([object]) => object))
  const roots: Array<unknown> = [...changedBuiltins, ...vm.templates.values(), ...ctx.modules.values(), ...ctx.namespaces.values()]
  for (const global of ctx.globalScope.values()) roots.push(global.value)
  for (const entry of bindings.values()) {
    if (entry.cell.v !== HOLE && !(entry.cell.v instanceof UnloadedCell)) roots.push(entry.cell.v)
  }
  const topCells = new Set<object>([...bindings.values()].map((b) => b.cell))
  const used = new Set<string>()
  const sources = sourcesOf(vm)
  walkGraph(roots, {
    specs: vmSpecs(),
    hosts: ctx.hosts,
    enter: (item) => {
      if (typeof item === "symbol" || anchorObjects.has(item)) return false
      if (item instanceof Code) {
        used.add(item.source.id)
        return false
      }
      if (item instanceof UnloadedCell || topCells.has(item)) return false
      if (item instanceof Obj && names.nameOf(item) !== undefined) return changedBuiltins.has(item)
      const node = nodeId(item as Parameters<typeof nodeId>[0])
      if (node !== undefined && sources.get(node.source)?.nodes[node.index] === item) {
        used.add(node.source)
        return false
      }
      return true
    },
  })
  return used
}

export interface IslandIndex {
  readonly sources: ReadonlyMap<string, Source>
  readonly cellToName: ReadonlyMap<object, string>
  readonly orphanToKey: ReadonlyMap<object, readonly [string, CellBindingKind]>
  readonly internals: ReadonlyMap<unknown, string>
}

/** Builds reusable lookup maps shared across every `captureIsland` call in one `unload()`. */
export const islandIndex = (
  vm: Vm,
  bindings: ReadonlyMap<string, SavedCellBinding>,
  orphans: ReadonlyMap<string, ReadonlyMap<CellBindingKind, Cell>>,
): IslandIndex => {
  if (vm.intrinsics.size === 0) vm.initIntrinsics()
  const cellToName = new Map<object, string>()
  for (const [name, entry] of bindings) cellToName.set(entry.cell, name)
  const orphanToKey = new Map<object, readonly [string, CellBindingKind]>()
  for (const [name, map] of orphans) {
    for (const [kind, cell] of map) orphanToKey.set(cell, [name, kind])
  }
  const internals = new Map<unknown, string>()
  for (const [name, value] of vm.intrinsics) if (!(value instanceof Obj)) internals.set(value, name)
  return { sources: sourcesOf(vm), cellToName, orphanToKey, internals }
}

/** Serializes one disjoint binding island (and the cell sources its closures need) to bytes for a `SessionStore`. */
export const captureIsland = (
  vm: Vm,
  options: {
    readonly island: ReadonlyArray<string>
    readonly bindings: ReadonlyMap<string, SavedCellBinding>
    readonly orphans: ReadonlyMap<string, ReadonlyMap<CellBindingKind, Cell>>
    readonly sources: ReadonlyMap<string, SavedCellSource>
    readonly index?: IslandIndex
  },
): Uint8Array | undefined => {
  if (vm.intrinsics.size === 0) vm.initIntrinsics()
  const ctx = vm.ctx
  const names = ctx.intrinsics
  const { sources, cellToName, orphanToKey, internals } =
    options.index ?? islandIndex(vm, options.bindings, options.orphans)
  const usedSources = new Set<string>()
  const lost: Array<string> = []
  const values = options.island.map((name) => options.bindings.get(name)!.cell.v)
  const encoded = encode(values, {
    nameOf: (value) => names.nameOf(value),
    unchanged: () => true,
    anchorOf: () => undefined,
    nodeId: (node) => {
      const id = nodeId(node)
      if (id === undefined || sources.get(id.source)?.nodes[id.index] !== node) return undefined
      usedSources.add(id.source)
      return [id.source, id.index]
    },
    lost,
    strict: false,
    hosts: ctx.hosts,
    specs: vmSpecs(),
    external: (value): Json | undefined => {
      if (value === HOLE) return "hole"
      if (value instanceof UnloadedCell) invalid("unexpected unloaded cell inside a loaded island.")
      if (typeof value === "symbol" || value instanceof Obj) return undefined
      const bindingName = cellToName.get(value)
      if (bindingName !== undefined) return ["session.cell", bindingName]
      const orphan = orphanToKey.get(value)
      if (orphan !== undefined) return ["session.orphan", orphan[0], orphan[1]]
      const internal = internals.get(value)
      if (internal !== undefined) return ["intrinsic", internal]
      const ref = codeRef(vm, value)
      if (ref !== undefined) usedSources.add((value as Code).source.id)
      return ref
    },
  })
  if (lost.length > 0) return undefined
  const headerSources = [...options.sources.values()]
    .filter((source) => usedSources.has(source.id))
    .map((source) => ({
      id: source.id,
      code: source.code,
      hash: source.textHash,
      bytecode: vm.sourceCodes.get(source.id)![0]!.source.hash,
      ...(source.typescript ? { typescript: true } : {}),
      outer: source.outer,
    }))
  return utf8Encoder.encode(
    JSON.stringify({
      format: FORMAT,
      build: buildId(),
      hosts: hostsId(ctx),
      names: [...options.island],
      sources: headerSources,
      roots: encoded.roots,
      records: encoded.records,
      ...(encoded.strings === undefined ? {} : { strings: encoded.strings }),
    }),
  )
}

/** Restores an unloaded binding island from `SessionStore` bytes and returns the decoded values in `expected` order. */
export const restoreIsland = (
  vm: Vm,
  bytes: Uint8Array,
  options: {
    readonly expected: ReadonlyArray<string>
    readonly bindings: ReadonlyMap<string, SavedCellBinding>
    readonly orphans: ReadonlyMap<string, ReadonlyMap<CellBindingKind, Cell>>
    readonly sources: Map<string, SavedCellSource>
    readonly parse: (code: string, id: string, typescript?: boolean) => Source
    readonly interruption: () => Interruption
  },
): ReadonlyArray<unknown> => {
  if (vm.intrinsics.size === 0) vm.initIntrinsics()
  let parsedJson: unknown
  try {
    parsedJson = JSON.parse(utf8Decoder.decode(bytes))
  } catch (error) {
    throw new SnapshotError(`Invalid island blob: ${error instanceof Error ? error.message : String(error)}`)
  }
  const raw = parsedJson as { readonly [key: string]: unknown }
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) invalid("island blob is not an object.")
  if (raw.format !== FORMAT) invalid(`island format ${String(raw.format)} is not ${FORMAT}.`)
  const expectedBuild = buildId()
  if (raw.build !== expectedBuild) {
    throw new SnapshotError(`Island was saved by another psychoscript build (${String(raw.build)}).`)
  }
  const ctx = vm.ctx
  if (typeof raw.hosts !== "string") invalid("island host globals hash is not text.")
  if (
    !Array.isArray(raw.names) ||
    raw.names.length !== options.expected.length ||
    raw.names.some((n, i) => n !== options.expected[i])
  ) {
    invalid("island binding names do not match.")
  }
  const rawSources = raw.sources
  const rawRoots = raw.roots
  const rawRecords = raw.records
  const rawStrings = raw.strings
  if (!Array.isArray(rawSources) || !Array.isArray(rawRoots) || !Array.isArray(rawRecords)) {
    return invalid("island blob is missing sources, roots, or records.")
  }
  if (rawStrings !== undefined && (!Array.isArray(rawStrings) || rawStrings.some((s) => typeof s !== "string"))) {
    return invalid("island string table is malformed.")
  }
  if (rawRoots.length !== options.expected.length) return invalid("island root count mismatch.")
  for (const rec of rawRecords) {
    if (typeof rec === "object" && rec !== null && (rec as { readonly t?: unknown }).t === "@") {
      return invalid("island blob cannot overwrite built-in objects.")
    }
  }

  const staged: Array<{ readonly id: string; readonly parsed: Source; readonly codes: ReadonlyArray<Code>; readonly meta: SavedCellSource }> = []
  const stagedCodes = new Map<string, ReadonlyArray<Code>>()
  const stagedSources = new Map<string, Source>()
  for (const item of rawSources) {
    if (typeof item !== "object" || item === null || Array.isArray(item)) return invalid("invalid island source.")
    const s = item as { readonly [key: string]: unknown }
    const id = s.id
    const code = s.code
    const textHash = s.hash
    const bytecode = s.bytecode
    const rawOuter = s.outer
    const rawTypescript = s.typescript
    if (
      typeof id !== "string" ||
      typeof code !== "string" ||
      typeof textHash !== "string" ||
      typeof bytecode !== "string" ||
      !Array.isArray(rawOuter) ||
      (rawTypescript !== undefined && typeof rawTypescript !== "boolean")
    ) {
      return invalid("invalid island source fields.")
    }
    if (hash(code) !== textHash) throw new SnapshotError(`Source ${id} does not match its hash.`)
    const outer: Array<readonly [string, CellBindingKind]> = rawOuter.map((pair: unknown) => {
      if (
        !Array.isArray(pair) ||
        pair.length !== 2 ||
        typeof pair[0] !== "string" ||
        typeof pair[1] !== "string" ||
        !BINDING_KINDS.has(pair[1])
      ) {
        return invalid("invalid island outer binding.")
      }
      return [pair[0], pair[1] as CellBindingKind] as const
    })
    const existing = vm.sourceCodes.get(id)
    if (existing !== undefined) {
      if (existing[0]!.source.hash !== bytecode) {
        throw new SnapshotError(`Source ${id} compiles to other bytecode in this build.`)
      }
      continue
    }
    if (stagedCodes.has(id)) return invalid(`duplicate island source ${id}.`)
    const parsed = options.parse(code, id, rawTypescript)
    if (parsed.id !== id) throw new SnapshotError(`Source ${id} is not a program source.`)
    const codes = compileCell(parsed, new Map(outer.map(([name, kind]) => [name, { kind }]))).codes
    if (codes[0]!.source.hash !== bytecode) {
      throw new SnapshotError(`Source ${id} compiles to other bytecode in this build.`)
    }
    stagedCodes.set(id, codes)
    stagedSources.set(id, parsed)
    staged.push({
      id,
      parsed,
      codes,
      meta: { id, code, textHash, outer, ...(rawTypescript ? { typescript: true as const } : {}) },
    })
  }

  const sources = sourcesOf(vm)
  for (const [id, source] of stagedSources) sources.set(id, source)
  const values = decode(
    { roots: rawRoots, records: rawRecords, ...(rawStrings === undefined ? {} : { strings: rawStrings }) },
    {
      named: (name) => ctx.intrinsics.valueOf(name),
      anchor: () => undefined,
      node: (source, index) => sources.get(source)?.nodes[index],
      interruption: options.interruption,
      hosts: ctx.hosts,
      specs: vmSpecs(),
      external: (data) => {
        if (data === "hole") return HOLE
        if (!Array.isArray(data)) return undefined
        if (data[0] === "session.cell" && typeof data[1] === "string") {
          return options.bindings.get(data[1])?.cell ?? invalid(`missing session binding ${data[1]}.`)
        }
        if (
          data[0] === "session.orphan" &&
          typeof data[1] === "string" &&
          typeof data[2] === "string" &&
          BINDING_KINDS.has(data[2])
        ) {
          const kind = data[2] as CellBindingKind
          const orphanMap = options.orphans.get(data[1])
          const orphan = orphanMap?.get(kind) ?? orphanMap?.values().next().value
          if (orphan !== undefined) return orphan
          // The orphan cell may have been promoted to a live binding (possibly under a new kind) after a later declaration succeeded.
          const promoted = options.bindings.get(data[1])
          if (promoted !== undefined) return promoted.cell
          return invalid(`missing session orphan ${data[1]}.`)
        }
        if (data[0] === "intrinsic" && typeof data[1] === "string") {
          const value = vm.intrinsics.get(data[1])
          return value instanceof Obj ? undefined : value
        }
        if (data[0] === "code" && typeof data[1] === "string" && typeof data[2] === "number") {
          return (vm.sourceCodes.get(data[1]) ?? stagedCodes.get(data[1]))?.[data[2]]
        }
        return undefined
      },
    },
  )
  for (const v of values) {
    if (v === HOLE || v instanceof Cell || v instanceof UnloadedCell) return invalid("invalid island root value.")
  }
  rejectSessionCellsInFrameRegs(rawRecords, values, options.bindings, options.orphans)
  for (const entry of staged) {
    ctx.sources.set(entry.id, entry.parsed)
    vm.sourceCodes.set(entry.id, entry.codes)
    options.sources.set(entry.id, entry.meta)
  }
  return values
}

// --- Helpers ---

// The objects a fresh runtime already has, saved by name and filled in place on restore.
const anchorsOf = (vm: Vm): ReadonlyArray<readonly [object, string]> => [
  [vm, "vm"],
  [vm.scheduler, "scheduler"],
  [vm.hosts, "hosts"],
  [vm.ctx, "ctx"],
  [vm.ctx.globalScope, "globals"],
  [vm.ctx.protector, "protector"],
]

// Every source a saved node can belong to: the programs, and the prelude's and the internal helpers' sources.
const sourcesOf = (vm: Vm): Map<string, Source> => {
  const sources = new Map(vm.ctx.sources)
  for (const codes of vm.sourceCodes.values()) {
    const source = codes[0]?.sourceObj
    if (source !== undefined) sources.set(source.id, source)
  }
  return sources
}

const codeRef = (vm: Vm, code: object): Json | undefined => {
  if (!(code instanceof Code)) return undefined
  if (vm.sourceCodes.get(code.source.id)?.[code.index] !== code) {
    throw new SnapshotError(`Codec gap: function ${code.index} of ${code.source.id} is not this run's code.`)
  }
  return ["code", code.source.id, code.index]
}

const invalid = (message: string): never => {
  throw new SnapshotError(`Invalid snapshot: ${message}`)
}

// A frame as saved, checked against its code before anything runs (§6.5): pc on an instruction, sp within the
// frame's registers, holes only in locals, finally tags in range, a mode it can complete by. Then its registers are
// padded to the code's size and its cells taken from its function.
function restoreFrame(frame: Frame): void {
  const code = frame.code as unknown
  if (!(code instanceof Code)) return invalid("a frame has no code.")
  const regs = frame.regs as unknown
  if (!Array.isArray(regs)) return invalid("a frame's registers are not a list.")
  const pc = frame.pc
  if (!Number.isSafeInteger(pc) || pc < 0 || pc >= code.code.length)
    return invalid(`a frame's pc ${pc} is out of range.`)
  const sp = frame.sp
  if (!Number.isSafeInteger(sp) || sp < code.locals || sp > code.locals + code.maxStack || regs.length !== sp) {
    return invalid(`a frame's stack pointer ${sp} is out of range.`)
  }
  for (let at = code.locals; at < sp; at++) if (regs[at] === HOLE) invalid("a hole is on a frame's operand stack.")
  for (let level = 0; level < code.finallyOffsets.length; level++) {
    const offset = code.finallyOffsets[level]!
    const tag = regs[code.finallies[offset]!]
    const targets = code.finallies[offset + 3]!
    if (
      tag !== HOLE &&
      tag !== undefined &&
      !(Number.isSafeInteger(tag) && (tag as number) >= 0 && (tag as number) < targets)
    ) {
      invalid(`a frame's finally tag ${String(tag)} is out of range.`)
    }
  }
  if (!(Object.values(Mode) as Array<number>).includes(frame.mode))
    invalid(`a frame's mode ${String(frame.mode)} is unknown.`)
  if (frame.mode === Mode.PROGRAM && (code.flags & CodeFlags.PROGRAM) === 0)
    invalid("a frame's mode does not fit its code.")
  const settles =
    frame.mode !== Mode.CALLER &&
    frame.mode !== Mode.CONSTRUCT &&
    frame.mode !== Mode.PROGRAM &&
    frame.mode !== Mode.BOUNDARY_OUT
  // A derived constructor's frame holds its new target until `super()` binds `this`; a concurrent session cell's
  // root `PROGRAM` / `BOUNDARY_OUT` frame holds its positive integer tag.
  const newTarget =
    frame.mode === Mode.CONSTRUCT && frame.target instanceof Fn && frame.target.klass !== undefined
  const cellTag =
    (frame.mode === Mode.PROGRAM || frame.mode === Mode.BOUNDARY_OUT) &&
    Number.isSafeInteger(frame.target) &&
    (frame.target as number) >= 1
  if (!settles && frame.target !== undefined && !newTarget && !cellTag) {
    invalid("a frame that settles nothing has a target.")
  }
  if ((frame.mode === Mode.ASYNC || frame.mode === Mode.REJECT_ONLY) && !(frame.target instanceof Resolving))
    invalid("an async frame does not settle a promise.")
  if (frame.mode === Mode.REDO) {
    const target = frame.target
    if (!(target instanceof Arr) || !Number.isSafeInteger(target.items[0]) || (target.items[0] as number) < 0)
      invalid("a getter frame does not say where its op starts.")
  }
  const fn = frame.fn as unknown
  if (fn !== null && !(fn instanceof Fn)) invalid("a frame's function is not a function.")
  if (fn instanceof Fn && fn.code !== code) invalid("a frame's function does not run its code.")
  if (typeof frame.counted !== "boolean") invalid("a frame's call depth flag is not a boolean.")
  if (frame.args !== undefined && !Array.isArray(frame.args)) invalid("a frame's arguments are not a list.")
  for (let at = sp, size = code.locals + code.maxStack; at < size; at++) regs.push(HOLE)
  frame.cells = fn instanceof Fn ? fn.cells : EMPTY_CELLS
}

// The job stack, checked: frames only, the program's frame only at the bottom, and a caller under every `CALLER` one.
function restoreStack(vm: Vm): void {
  const timers = vm.timers as unknown
  if (!Array.isArray(timers) || timers.some((signal) => !(signal instanceof AbortSignalObj))) {
    invalid("the timer list is not AbortSignals.")
  }
  if (typeof vm.timerNow !== "number" || !Number.isFinite(vm.timerNow) || vm.timerNow < 0) {
    invalid("the timer clock is invalid.")
  }
  if (!Number.isSafeInteger(vm.turn) || vm.turn < 0) invalid("the macrotask turn counter is invalid.")
  const frames = vm.frames as unknown
  if (!Array.isArray(frames) || frames.some((frame) => !(frame instanceof Frame)))
    invalid("the job stack is not frames.")
  vm.frames.forEach((frame, at) => {
    const bottomOnly = frame.mode === Mode.PROGRAM || frame.mode === Mode.BOUNDARY_OUT
    const above = frame.mode === Mode.CALLER || frame.mode === Mode.REDO || frame.mode === Mode.CONSTRUCT
    if ((at === 0 && above) || (at > 0 && bottomOnly)) invalid("a frame is out of place on the job stack.")
    // A getter frame's op runs again in the frame under it.
    if (
      frame.mode === Mode.REDO &&
      at > 0 &&
      ((frame.target as Arr).items[0] as number) >= vm.frames[at - 1]!.code.code.length
    )
      invalid("a getter frame's op is outside its caller's code.")
  })
  if (!Number.isSafeInteger(vm.depth) || vm.depth < 0) invalid("the call depth is not a count.")
}

// A closure's code and cells, checked; its length comes from its code.
function restoreFn(fn: Fn): void {
  const code = fn.code as unknown
  if (!(code instanceof Code)) return invalid("a closure has no code.")
  const cells = fn.cells as unknown
  if (
    !Array.isArray(cells) ||
    cells.length !== code.captures.length >>> 1 ||
    cells.some((cell) => !(cell instanceof Cell))
  ) {
    invalid("a closure's cells do not match its captures.")
  }
  Object.assign(fn, { length: code.length })
}
