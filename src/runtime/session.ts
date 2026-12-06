import { compileCell } from "../compiler/compile.js"
import type { CellBindingKind } from "../compiler/scope.js"
import { fromJson, type Json } from "../data.js"
import { Cell, HOLE, UnloadedCell } from "../opcodes.js"
import {
  type BindingSummary,
  captureIsland,
  islandIndex,
  liveSourceIds,
  planUnload,
  restoreIsland,
  type SavedCellBinding,
  type SavedCellSource,
} from "../snapshot.js"
import { fromBytes, hash, header, type Snapshot, SnapshotError, toBytes } from "../snapshot/snapshot.js"
import { Interrupted } from "./contract.js"
import { normalizeError } from "./errors.js"
import {
  checkDurableCalls,
  checkMaxBytes,
  finishExecution,
  instantiate,
  makeProgram,
  type Outcome,
  parseProgram,
  type Result,
  Running,
  type RunOptions,
  type Setup,
  SuspendError,
} from "./execute.js"
import type { Interpreter } from "./interpreter.js"
import type { Binding, Diagnostic } from "./model.js"
import { Arr, ArrayBufferObj, Bytes, DataViewObj, MapObj, Obj, SetObj, type Value } from "./objects.js"
import type { ProgramOptions, SuspendOptions } from "./options.js"
import { typeofValue } from "./references.js"
import { Interruption } from "./signals.js"

export type SessionBindingKind = CellBindingKind

/** Pluggable blob storage for unloading cold top-level bindings out of memory. */
export type SessionStore = {
  /** Stores an unloaded binding group's bytes and returns its opaque key (sync or async). */
  readonly put: (bytes: Uint8Array) => string | Promise<string>
  /** Loads bytes previously returned by `put` (sync or async). */
  readonly get: (key: string) => Uint8Array | Promise<Uint8Array>
}

export type SessionOptions = ProgramOptions & {
  /** Optional store enabling `session.unload()` and lazy loading of unloaded bindings on access. */
  readonly store?: SessionStore | undefined
}

export type RestoreSessionOptions = {
  /** Required when the saved session contains unloaded bindings. */
  readonly store?: SessionStore | undefined
}

export type UnloadResult = {
  /** Bindings written to `store` and cleared from memory. */
  readonly unloaded: ReadonlyArray<string>
  /** Requested bindings kept in memory because they share state with a non-target loaded binding or mutated built-in. */
  readonly skipped: ReadonlyArray<string>
  /** Store keys written during this unload call. */
  readonly keys: ReadonlyArray<string>
}

/** A shallow summary of one initialized top-level binding in a session. */
export type SessionBinding = {
  readonly name: string
  readonly kind: SessionBindingKind
  readonly type: string
  /** String length, item/entry/property count, or byte length, depending on the value. */
  readonly sizeHint: number
  readonly preview: string
  /** The cell id that first created this binding. */
  readonly cellId: string
  /** Monotonic cell number when this binding was last created, referenced, or loaded. */
  readonly lastCell: number
  /** Whether the binding's value is currently resident in memory (`false` while unloaded to `store`). */
  readonly loaded: boolean
  /** Opaque `SessionStore` key when `loaded` is `false`. */
  readonly storeKey?: string
}

/**
 * A persistent interpreter session: top-level declarations live in `Cell`s across sequential `eval` calls,
 * host globals stay attached across calls, cold bindings can be unloaded to an optional `SessionStore` and
 * faulted back in (sync or async) on demand, and idle state serializes with the VM's snapshot format.
 */
export class CellSession<R = never> {
  private readonly bindingsMap = new Map<string, SavedCellBinding>()
  private readonly orphans = new Map<string, Map<CellBindingKind, Cell>>()
  private readonly sources = new Map<string, SavedCellSource>()
  private readonly ctx: Interpreter<R>
  private readonly setup: Setup<R>
  private readonly run: { id: string; metadata: Json }
  private readonly hostNames: ReadonlySet<string>
  private readonly store: SessionStore | undefined
  private nextSource = 0
  private busy = false
  private suspended = false
  private runToken = 0

  private constructor(
    setup: Setup<R>,
    run: { id: string; metadata: Json },
    ctx: Interpreter<R>,
    hostNames: ReadonlySet<string>,
    store: SessionStore | undefined,
  ) {
    this.setup = setup
    this.run = run
    this.ctx = ctx
    this.hostNames = hostNames
    this.store = store
    ctx.vm.sessionCells = this.bindingsMap
    ctx.vm.hosts.runId = run.id
  }

  static create<R>(setup: Setup<R>, options?: SessionOptions): CellSession<R> {
    const run = { id: options?.runId ?? crypto.randomUUID(), metadata: null as Json }
    const hostNames = new Set<string>()
    const ctx = instantiate(setup, run, options?.bindings, true, hostNames)
    return new CellSession(setup, run, ctx, hostNames, options?.store)
  }

  static restore<R>(
    setup: Setup<R>,
    saved: Snapshot | Uint8Array | unknown,
    options?: RestoreSessionOptions,
  ): CellSession<R> {
    try {
      const state = saved instanceof Uint8Array ? fromBytes(saved) : saved
      const saw = header(state)
      if (saw.session === undefined) {
        throw new SnapshotError("This state is a suspended run; resume it with runtime.resume().")
      }
      const resumed: Setup<R> = {
        ...setup,
        limits: {
          timeoutMs: saw.limits.timeoutMs ?? undefined,
          maxOutputBytes: saw.limits.maxOutputBytes ?? undefined,
          maxValueDepth: saw.limits.maxValueDepth,
        },
      }
      const run = { id: saw.runId, metadata: saw.metadata }
      const hostNames = new Set<string>()
      const ctx = instantiate(resumed, run, undefined, true, hostNames)
      const freshGlobals = new Map(ctx.globalScope)
      const session = new CellSession(resumed, run, ctx, hostNames, options?.store)
      const snapshot = ctx.vm.restore(state, {
        parse: parseSavedSource,
        interruption: () => new Interruption(),
        session: {
          bindings: session.bindingsMap,
          orphans: session.orphans,
          hasStore: options?.store !== undefined,
        },
      })
      // Re-bind the restoring runtime's host globals (which win over saved session bindings, matching Interpreter.attach)
      // and restore any built-in previously shadowed by a host global that this runtime no longer defines.
      for (const [name, binding] of freshGlobals) {
        if (hostNames.has(name) || !ctx.globalScope.has(name)) ctx.globalScope.set(name, binding)
      }
      for (const source of snapshot.header.sources) {
        session.sources.set(source.id, {
          id: source.id,
          code: source.code,
          textHash: source.hash,
          outer: source.outer!,
        })
      }
      session.nextSource = snapshot.header.session!.nextSource
      return session
    } catch (error) {
      throw error instanceof SnapshotError ? error : new SnapshotError(String(error))
    }
  }

  static resume<R>(
    setup: Setup<R>,
    saved: Snapshot | Uint8Array | unknown,
    options?: RestoreSessionOptions,
  ): { readonly session: CellSession<R>; readonly program: ReturnType<typeof makeProgram<R>> } {
    try {
      const state = saved instanceof Uint8Array ? fromBytes(saved) : saved
      const saw = header(state)
      if (saw.session === undefined) {
        throw new SnapshotError("This state is a suspended run; resume it with runtime.resume().")
      }
      if (!saw.session.suspended) {
        throw new SnapshotError("This session snapshot is idle; restore it with runtime.experimental.restore().")
      }
      const resumed: Setup<R> = {
        ...setup,
        limits: {
          timeoutMs: saw.limits.timeoutMs ?? undefined,
          maxOutputBytes: saw.limits.maxOutputBytes ?? undefined,
          maxValueDepth: saw.limits.maxValueDepth,
        },
      }
      const run = { id: saw.runId, metadata: saw.metadata }
      const hostNames = new Set<string>()
      const ctx = instantiate(resumed, run, undefined, true, hostNames)
      const session = new CellSession(resumed, run, ctx, hostNames, options?.store)
      const pendingMap = new Map<string, unknown>()
      const snapshot = ctx.vm.restore(state, {
        parse: parseSavedSource,
        interruption: () => new Interruption(),
        session: {
          bindings: session.bindingsMap,
          orphans: session.orphans,
          pending: pendingMap,
          hasStore: options?.store !== undefined,
          allowSuspended: true,
        },
      })
      checkDurableCalls(ctx)
      for (const source of snapshot.header.sources) {
        session.sources.set(source.id, {
          id: source.id,
          code: source.code,
          textHash: source.hash,
          outer: source.outer!,
        })
      }
      session.nextSource = snapshot.header.session!.nextSource
      session.busy = true
      const pending: PendingCell = {
        currentCell: pendingMap.get("currentCell") as number,
        added: [...(pendingMap.get("added") as ReadonlyArray<string>)],
        rekinded: [...(pendingMap.get("rekinded") as ReadonlyArray<RekindedEntry>)],
        savedBindings: [...(pendingMap.get("savedBindings") as ReadonlyArray<readonly [string, Binding | undefined]>)],
      }
      return {
        session,
        program: session.wrapCellProgram(pending, snapshot.header.budget.activeMs, true, () => [ctx, session.run] as const),
      }
    } catch (error) {
      throw error instanceof SnapshotError ? error : new SnapshotError(String(error))
    }
  }

  /** Evaluates one cell against this session's persistent top-level bindings. */
  async runCell(code: string, options?: ProgramOptions & RunOptions): Promise<Result> {
    return finishExecution(this.cellProgram(code, options).run(options))
  }

  /** Returns a one-shot suspendable program that executes one cell against this session's bindings. */
  cellProgram(code: string, options?: ProgramOptions): ReturnType<typeof makeProgram<R>> {
    const ctx = this.ctx
    const pending: PendingCell = {
      currentCell: this.nextSource,
      added: [],
      rekinded: [],
      savedBindings: [],
    }
    return this.wrapCellProgram(pending, 0, false, () => {
      applyCellBindings(ctx, this.hostNames, options?.bindings, pending.savedBindings)
      if (options?.runId !== undefined) {
        this.run.id = options.runId
        ctx.vm.hosts.runId = options.runId
        ctx.vm.hosts.nextID = 0
      }
      const failed = (error: Diagnostic): Result => ({ ok: false, error, metadata: this.run.metadata })
      if (code.trim().length === 0) return failed({ kind: "ParseError", message: "Code cannot be empty." })
      const id = nextCellId(ctx, this.nextSource)
      const parsed = parseProgram(code, id.name)
      if (!parsed.ok) return failed(parsed.error)
      const outer = [...this.bindingsMap.entries()].map(([name, binding]) => [name, binding.kind] as const)
      try {
        const compiled = compileCell(parsed.source, this.bindingsMap)
        const staged = new Map<string, SavedCellBinding>()
        for (const [name, kind] of compiled.declarations) {
          const existing = this.bindingsMap.get(name)
          if (existing !== undefined) {
            if (existing.kind !== kind && (existing.kind === "let" || existing.kind === "const")) {
              const prev = existing.cell.v
              pending.rekinded.push(
                prev instanceof UnloadedCell
                  ? { name, prevKind: existing.kind, prevUnloadedKey: prev.key }
                  : { name, prevKind: existing.kind, prevValue: prev },
              )
              existing.kind = kind
            }
            continue
          }
          const orphanMap = this.orphans.get(name)
          const orphan = orphanMap?.get(kind)
          if (orphan !== undefined) {
            orphanMap!.delete(kind)
            if (orphanMap!.size === 0) this.orphans.delete(name)
          }
          staged.set(name, {
            kind,
            cell: orphan ?? new Cell(kind === "var" ? undefined : HOLE),
            cellId: id.name,
            lastCell: id.counter,
          })
        }
        for (const [name, binding] of staged) {
          this.bindingsMap.set(name, binding)
          pending.added.push(name)
        }
        const upvalNames = compiled.codes[0]!.upvalNames
        const cells = upvalNames.map((name) => {
          const binding = this.bindingsMap.get(name)!
          binding.lastCell = id.counter
          return binding.cell
        })
        pending.currentCell = id.counter
        this.nextSource = id.counter
        this.sources.set(id.name, { id: id.name, code, textHash: hash(code), outer })
        ctx.vm.start(parsed.source, compiled.codes, cells)
        return [ctx, this.run] as const
      } catch (error) {
        return failed(normalizeError(error))
      }
    })
  }

  private wrapCellProgram(
    pending: PendingCell,
    activeBefore: number,
    resuming: boolean,
    prepare: () => readonly [Interpreter<R>, { id: string; metadata: Json }] | Result,
  ): ReturnType<typeof makeProgram<R>> {
    let activeSignal: AbortSignal | undefined
    let owned = resuming
    let cleaned = false
    const finalized = Promise.withResolvers<void>()
    const inner = makeProgram<R>(() => {
      if (activeSignal?.aborted) throw new Interrupted()
      if (!resuming) {
        if (this.suspended) {
          throw new Error("This session was suspended; resume its snapshot with runtime.experimental.resume().")
        }
        if (this.busy) throw new Error("A cell is already running in this session.")
        this.busy = true
        owned = true
      }
      const token = ++this.runToken
      const onFault =
        this.store === undefined
          ? undefined
          : (unloaded: UnloadedCell) => this.faultIn(unloaded, token, pending.currentCell, activeSignal)
      const sessionCapture = () => ({
        bindings: this.bindingsMap,
        orphans: this.orphans,
        sources: this.sources,
        nextSource: this.nextSource,
        pending: encodePendingCell(pending),
      })
      const onSuspend = () => {
        this.suspended = true
        this.runToken++
      }
      return new Running(this.setup, activeBefore, prepare, resuming, true, onFault, sessionCapture, onSuspend)
    })
    return {
      run: async (runOptions?: RunOptions): Promise<Outcome> => {
        activeSignal = runOptions?.signal
        let outcome: Outcome | undefined
        try {
          outcome = await inner.run(runOptions)
          return outcome
        } finally {
          if (owned && !cleaned && outcome?.ok !== "suspended" && !this.suspended) {
            cleaned = true
            this.finishPending(pending, outcome)
          }
          finalized.resolve()
        }
      },
      suspend: async (maxBytes?: number): Promise<Outcome> => {
        const outcome = await inner.suspend(maxBytes)
        if (outcome.ok !== "suspended") await finalized.promise
        return outcome
      },
    }
  }

  private finishPending(pending: PendingCell, outcome: Outcome | undefined): void {
    if (outcome === undefined || outcome.ok === false) {
      for (const item of pending.rekinded) {
        const binding = this.bindingsMap.get(item.name)
        if (binding === undefined) continue
        const cur = binding.cell.v
        const unchanged =
          item.prevUnloadedKey !== undefined
            ? cur instanceof UnloadedCell && cur.key === item.prevUnloadedKey
            : cur === item.prevValue
        if (unchanged) binding.kind = item.prevKind
      }
    }
    for (const name of pending.added) {
      const binding = this.bindingsMap.get(name)
      if (binding === undefined) continue
      if (binding.cell.v === HOLE) {
        this.bindingsMap.delete(name)
        const orphans = this.orphans.get(name) ?? new Map<CellBindingKind, Cell>()
        orphans.set(binding.kind, binding.cell)
        this.orphans.set(name, orphans)
      }
    }
    for (const binding of this.bindingsMap.values()) {
      if (!(binding.cell.v instanceof UnloadedCell) && binding.summary !== undefined) delete binding.summary
    }
    this.runToken++
    restoreCellBindings(this.ctx, pending.savedBindings)
    this.ctx.vm.finishCell()
    this.ctx.logs.length = 0
    this.busy = false
  }

  /**
   * Moves cold top-level bindings to `store` and frees them from memory. Omit `names` to unload all eligible
   * loaded bindings. Also drops live cell source ASTs/bytecode no longer reachable from remaining loaded bindings.
   */
  async unload(names?: ReadonlyArray<string>): Promise<UnloadResult> {
    if (this.store === undefined) {
      throw new SuspendError({ message: "The session has no store configured for unloading bindings.", running: [] })
    }
    if (this.suspended) {
      throw new SuspendError({
        message: "This session was suspended; resume its snapshot with runtime.experimental.resume().",
        running: [],
      })
    }
    if (this.busy) {
      throw new SuspendError({ message: "The session can't unload bindings while busy.", running: [] })
    }
    this.busy = true
    try {
      const requested = names ?? [...this.bindingsMap.keys()]
      const plan = planUnload(this.ctx.vm, this.bindingsMap, this.orphans, requested)
      const skipped = [...plan.skipped]
      const unloaded: Array<string> = []
      const keys: Array<string> = []
      const index = plan.islands.length > 0 ? islandIndex(this.ctx.vm, this.bindingsMap, this.orphans) : undefined
      for (const island of plan.islands) {
        const bytes = captureIsland(this.ctx.vm, {
          island,
          bindings: this.bindingsMap,
          orphans: this.orphans,
          sources: this.sources,
          index,
        })
        if (bytes === undefined) {
          skipped.push(...island)
          continue
        }
        const putResult = this.store.put(bytes)
        const key = putResult instanceof Promise ? await putResult : putResult
        if (typeof key !== "string" || key.length === 0) {
          throw new SuspendError({ message: "SessionStore.put() must return a non-empty string key.", running: [] })
        }
        const token = new UnloadedCell(key, [...island])
        for (const name of island) {
          const entry = this.bindingsMap.get(name)!
          entry.summary = summarize(entry.cell.v as Value)
          entry.cell.v = token
          unloaded.push(name)
        }
        this.ctx.vm.unloadedCount += island.length
        keys.push(key)
      }
      this.pruneLiveSources()
      return { unloaded, skipped, keys }
    } catch (error) {
      if (error instanceof SuspendError) throw error
      throw new SuspendError({
        message: `Failed to unload session bindings: ${error instanceof Error ? error.message : String(error)}`,
        running: [],
      })
    } finally {
      this.busy = false
    }
  }

  /** Serializes this session's idle state to a snapshot. Fails with `SuspendError` while busy or over `maxBytes`. */
  save(options?: SuspendOptions): Snapshot {
    checkMaxBytes(options?.maxBytes)
    if (this.suspended) {
      throw new SuspendError({
        message: "This session was suspended; resume its snapshot with runtime.experimental.resume().",
        running: [],
      })
    }
    if (this.busy) {
      throw new SuspendError({ message: "The session can't be saved while a cell is running.", running: [] })
    }
    const limits = this.setup.limits
    // Omit unreferenced host globals from globalScope so an idle snapshot can restore on a runtime whose host set
    // changed; direct references in bindings/closures, cached modules, and mutated host objects are still encoded.
    const savedHosts: Array<readonly [string, Binding]> = []
    for (const name of this.hostNames) {
      const binding = this.ctx.globalScope.get(name)
      if (binding === undefined) continue
      savedHosts.push([name, binding])
      this.ctx.globalScope.delete(name)
    }
    let snapshot: Snapshot
    try {
      snapshot = this.ctx.vm.capture({
        limits: {
          timeoutMs: limits.timeoutMs ?? null,
          maxOutputBytes: limits.maxOutputBytes ?? null,
          ...(limits.maxValueDepth === undefined ? {} : { maxValueDepth: limits.maxValueDepth }),
        },
        activeMs: 0,
        metadata: this.run.metadata,
        strict: false,
        session: {
          bindings: this.bindingsMap,
          orphans: this.orphans,
          sources: this.sources,
          nextSource: this.nextSource,
        },
      }).snapshot
    } catch (error) {
      throw new SuspendError({
        message: `The session's state couldn't be saved: ${error instanceof Error ? error.message : String(error)}`,
        running: [],
      })
    } finally {
      for (const [name, binding] of savedHosts) this.ctx.globalScope.set(name, binding)
    }
    if (this.sources.size > snapshot.header.sources.length) {
      this.dropUnusedSources(new Set(snapshot.header.sources.map((source) => source.id)))
    }
    if (options?.maxBytes !== undefined) {
      const size = toBytes(snapshot).byteLength
      if (size > options.maxBytes) {
        throw new SuspendError({
          message: `The session's state takes ${size} bytes, more than the ${options.maxBytes}-byte limit, so it couldn't be saved.`,
          running: [],
        })
      }
    }
    return snapshot
  }

  /** Shallow summary of initialized top-level bindings. Never invokes getters, traverses values, or reads `store`. */
  bindings(): ReadonlyArray<SessionBinding> {
    const entries: Array<SessionBinding> = []
    for (const [name, binding] of this.bindingsMap) {
      if (binding.cell.v === HOLE) continue
      if (binding.cell.v instanceof UnloadedCell) {
        const info = binding.summary ?? { type: "unknown", sizeHint: 0, preview: "[unloaded]" }
        entries.push({
          name,
          kind: binding.kind,
          type: info.type,
          sizeHint: info.sizeHint,
          preview: info.preview,
          cellId: binding.cellId,
          lastCell: binding.lastCell,
          loaded: false,
          storeKey: binding.cell.v.key,
        })
        continue
      }
      const info = summarize(binding.cell.v as Value)
      entries.push({
        name,
        kind: binding.kind,
        type: info.type,
        sizeHint: info.sizeHint,
        preview: info.preview,
        cellId: binding.cellId,
        lastCell: binding.lastCell,
        loaded: true,
      })
    }
    return entries
  }

  private faultIn(
    unloaded: UnloadedCell,
    token: number,
    currentCell: number,
    signal: AbortSignal | undefined,
  ): void | Promise<void> {
    if (signal?.aborted || this.runToken !== token) throw new Interrupted()
    const apply = (bytes: Uint8Array) => {
      if (signal?.aborted || this.runToken !== token) throw new Interrupted()
      if (!(bytes instanceof Uint8Array)) {
        throw new SnapshotError(`SessionStore.get(${JSON.stringify(unloaded.key)}) did not return a Uint8Array.`)
      }
      // If another fault already populated this island, avoid overwriting newer mutations.
      if (!unloaded.names.some((name) => this.bindingsMap.get(name)?.cell.v === unloaded)) return
      const values = restoreIsland(this.ctx.vm, bytes, {
        expected: unloaded.names,
        bindings: this.bindingsMap,
        orphans: this.orphans,
        sources: this.sources,
        parse: parseSavedSource,
        interruption: () => new Interruption(),
      })
      for (let i = 0; i < unloaded.names.length; i++) {
        const entry = this.bindingsMap.get(unloaded.names[i]!)!
        if (entry.cell.v !== unloaded) continue
        this.ctx.vm.unloadedCount--
        entry.cell.v = values[i]
        delete entry.summary
        entry.lastCell = currentCell
      }
    }
    const result = this.store!.get(unloaded.key)
    return result instanceof Promise ? result.then(apply) : apply(result)
  }

  private pruneLiveSources(): void {
    this.dropUnusedSources(liveSourceIds(this.ctx.vm, this.bindingsMap))
  }

  private dropUnusedSources(used: ReadonlySet<string>): void {
    for (const id of [...this.sources.keys()]) {
      if (used.has(id)) continue
      this.sources.delete(id)
      this.ctx.sources.delete(id)
      this.ctx.vm.sourceCodes.delete(id)
    }
  }
}

type RekindedEntry = {
  readonly name: string
  readonly prevKind: CellBindingKind
  readonly prevValue?: unknown
  readonly prevUnloadedKey?: string
}

type PendingCell = {
  currentCell: number
  readonly added: Array<string>
  readonly rekinded: Array<RekindedEntry>
  readonly savedBindings: Array<readonly [string, Binding | undefined]>
}

const encodePendingCell = (pending: PendingCell): Map<string, unknown> =>
  new Map<string, unknown>([
    ["currentCell", pending.currentCell],
    ["added", [...pending.added]],
    ["rekinded", pending.rekinded.map((item) => ({ ...item }))],
    ["savedBindings", pending.savedBindings.map(([name, prev]) => [name, prev])],
  ])

const parseSavedSource = (code: string, id: string) => {
  const parsed = parseProgram(code, id)
  if (!parsed.ok) throw new SnapshotError(`A saved source no longer parses: ${parsed.error.message}`)
  return parsed.source
}

const nextCellId = (ctx: Interpreter<unknown>, current: number): { readonly counter: number; readonly name: string } => {
  let counter = current + 1
  while (ctx.sources.has(`cell-${counter}`)) counter++
  return { counter, name: `cell-${counter}` }
}

const applyCellBindings = (
  ctx: Interpreter<unknown>,
  hostNames: ReadonlySet<string>,
  bindings: Readonly<Record<string, Json>> | undefined,
  saved: Array<readonly [string, Binding | undefined]>,
): void => {
  if (bindings === undefined) return
  for (const [name, value] of Object.entries(bindings)) {
    if (hostNames.has(name)) continue
    const converted = fromJson(ctx, value)
    saved.push([name, ctx.globalScope.get(name)])
    ctx.globalScope.set(name, { value: converted })
  }
}

const restoreCellBindings = (
  ctx: Interpreter<unknown>,
  saved: ReadonlyArray<readonly [string, Binding | undefined]>,
): void => {
  for (const [name, previous] of saved) {
    if (previous === undefined) ctx.globalScope.delete(name)
    else ctx.globalScope.set(name, previous)
  }
}

const summarize = (value: Value): BindingSummary => {
  const type = value === null ? "null" : typeofValue(value)
  return { type, sizeHint: sizeOf(value), preview: previewOf(value, type) }
}

const sizeOf = (value: Value): number => {
  if (typeof value === "string") return value.length
  if (value instanceof Arr) return value.items.length
  if (value instanceof MapObj) return value.map.size
  if (value instanceof SetObj) return value.set.size
  if (value instanceof ArrayBufferObj) return value.data.byteLength
  if (value instanceof DataViewObj) return value.view.byteLength
  if (value instanceof Bytes) return value.bytes.byteLength
  return value instanceof Obj ? value.props.size : 0
}

const previewOf = (value: Value, type: string): string => {
  if (typeof value === "string") return JSON.stringify(value.slice(0, 80)) + (value.length > 80 ? "…" : "")
  if (value instanceof Obj) return `[${value.tag}]`
  if (typeof value === "bigint") return value < -(1n << 64n) || value >= 1n << 64n ? "[bigint]" : `${value}n`
  if (typeof value === "object" && value !== null) return `[${type}]`
  return String(value)
}
