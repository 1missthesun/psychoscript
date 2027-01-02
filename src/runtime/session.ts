import { compileCell } from "../compiler/compile.js"
import type { CellBindingKind } from "../compiler/scope.js"
import { fromJson, type Json } from "../data.js"
import { Cell, HOLE, UnloadedCell } from "../opcodes.js"
import {
  type BindingSummary,
  captureIsland,
  type IslandIndex,
  islandIndex,
  liveSourceIds,
  planUnload,
  restoreIsland,
  type SavedCellBinding,
  type SavedCellSource,
} from "../snapshot.js"
import { fromBytes, hash, header, type Snapshot, SnapshotError, toBytes } from "../snapshot/snapshot.js"
import { Interrupted } from "./contract.js"
import { Driver, stillUnloaded, yieldToHost } from "./driver.js"
import { normalizeError } from "./errors.js"
import {
  boundOutput,
  captureSuspended,
  checkDurableCalls,
  checkMaxBytes,
  finishExecution,
  instantiate,
  missingGlobalObject,
  type Outcome,
  parseSource,
  type Result,
  type RunOptions,
  savedGlobalObject,
  type Setup,
  type Suspended,
  SuspendError,
} from "./execute.js"
import type { Interpreter } from "./interpreter.js"
import { type Binding, type Diagnostic, PendingThrow } from "./model.js"
import { Arr, ArrayBufferObj, DataViewObj, isPlainObject, MapObj, Obj, ownKeys, SetObj, TypedArrayObj, type Value } from "./objects.js"
import type { ProgramOptions, SuspendOptions } from "./options.js"
import { typeofValue } from "./references.js"
import { type Completion, Interruption } from "./signals.js"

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
  /**
   * Whether the restored session's new cells default to erasable TypeScript (see `CompileOptions.typescript`).
   * Defaults to the restoring runtime's `typescript` option. Saved cells keep the mode they were written in.
   */
  readonly typescript?: boolean | undefined
}

export type UnloadResult = {
  /** Bindings written to `store` and cleared from memory. */
  readonly unloaded: ReadonlyArray<string>
  /** Requested bindings kept in memory because they share state with a non-target loaded binding or mutated built-in. */
  readonly skipped: ReadonlyArray<string>
  /** Store keys written during this unload call. */
  readonly keys: ReadonlyArray<string>
}

export type TrimOptions = {
  /** Unload a group only when none of its bindings was used in this many of the latest cells. Default 1. */
  readonly idleCells?: number
  /** Keep groups estimated at fewer encoded bytes than this. Default 16 KiB. */
  readonly minBytes?: number
  /** Unload every group that can be, ignoring `idleCells` and `minBytes`, for example before releasing the session. */
  readonly all?: boolean
}

export type TrimResult = {
  /** Groups of bindings written to `store` and cleared from memory, with their encoded size. */
  readonly unloaded: ReadonlyArray<{ readonly names: ReadonlyArray<string>; readonly bytes: number }>
  /** Idle groups kept in memory because they share state with `sharedWith`, bindings used in the latest cells. */
  readonly skipped: ReadonlyArray<{ readonly names: ReadonlyArray<string>; readonly sharedWith: ReadonlyArray<string> }>
  /** How many unloaded groups were loaded back from `store` since the last `trim()`. */
  readonly reloads: number
}

/** A summary of one initialized top-level binding in a session. */
export type SessionBinding = {
  readonly name: string
  readonly kind: SessionBindingKind
  readonly type: string
  /**
   * String length, item/entry/property count, or byte length, depending on the value, summed over what its elements,
   * entries and data properties reach. A big object or graph is sampled, so its hint is an estimate.
   */
  readonly sizeHint: number
  readonly preview: string
  /** The cell id that first created this binding. */
  readonly cellId: string
  /** Monotonic cell number when this binding was last created, referenced, or loaded. */
  readonly lastCell: number
  /**
   * The latest cell that read or wrote this binding as it ran, even when an earlier cell still running uses it after: its
   * declaration, any read (`typeof x` too) or assignment, including through closures made in earlier cells. A cell that
   * only names it in code that didn't run doesn't count.
   */
  readonly lastUsedCell: number
  /** Whether the binding's value is currently resident in memory (`false` while unloaded to `store`). */
  readonly loaded: boolean
  /** Opaque `SessionStore` key when `loaded` is `false`. */
  readonly storeKey?: string
}

/** Internal one-shot program handle matching `makeProgram`'s shape. */
export type CellProgramHandle = {
  readonly run: (options?: RunOptions) => Promise<Outcome>
  readonly suspend: (maxBytes?: number) => Promise<Outcome>
}

/**
 * A persistent interpreter session: top-level declarations live in `Cell`s across sequential or cooperatively
 * concurrent `eval` / `program` calls, host globals stay attached across calls, cold bindings can be unloaded to an
 * optional `SessionStore` and faulted back in (sync or async) on demand, and idle or in-flight state serializes with
 * the VM's snapshot format.
 */
export class CellSession<R = never> {
  private readonly bindingsMap = new Map<string, SavedCellBinding>()
  private readonly orphans = new Map<string, Map<CellBindingKind, Cell>>()
  private readonly sources = new Map<string, SavedCellSource>()
  private readonly active = new Map<number, LiveCell>()
  private readonly inflightFaults = new Map<string, Promise<void>>()
  private readonly appliedPrev: Array<readonly [string, Binding | undefined]> = []
  private readonly idleLogs: Array<string>
  private readonly baseRunId: string
  private readonly ctx: Interpreter<R>
  private readonly setup: Setup<R>
  private readonly run: { id: string; metadata: Json }
  private readonly hostNames: ReadonlySet<string>
  private readonly store: SessionStore | undefined
  private readonly typescript: boolean
  private driver: Driver | undefined = undefined
  private appliedTag: number | undefined = undefined
  private nextSource = 0
  private nextTag = 1
  private stoppingCount = 0
  private preparingFaults = 0
  private unloading = false
  private suspended = false
  private faultEpoch = 0
  private reloads = 0
  // `trim()`'s memory of each binding's last use when it last considered it, and of the bindings that kept groups in.
  private readonly trimmed = new Map<string, number>()
  private trimPinners = new Set<string>()

  private constructor(
    setup: Setup<R>,
    run: { id: string; metadata: Json },
    ctx: Interpreter<R>,
    hostNames: ReadonlySet<string>,
    store: SessionStore | undefined,
    typescript: boolean,
  ) {
    this.setup = setup
    this.run = run
    this.baseRunId = run.id
    this.ctx = ctx
    this.idleLogs = ctx.logs
    this.hostNames = hostNames
    this.store = store
    this.typescript = typescript
    ctx.vm.sessionCells = this.bindingsMap
    ctx.vm.hosts.runId = run.id
    ctx.vm.onTagChange = (tag) => this.switchTag(tag)
    ctx.vm.cellTdzOwner = (name, tag) => this.isPendingInOtherCell(name, tag)
  }

  private get busy(): boolean {
    return this.active.size > 0 || this.stoppingCount > 0 || this.preparingFaults > 0 || this.unloading
  }

  private hasLiveCells(): boolean {
    for (const cell of this.active.values()) if (!cell.done) return true
    return false
  }

  private isPendingInOtherCell(name: string, tag: number | undefined): boolean {
    const current = tag === undefined ? undefined : this.active.get(tag)
    if (current?.added.some((entry) => entry.name === name && entry.binding.cell.v === HOLE)) return false
    for (const cell of this.active.values()) {
      if (!cell.done && cell.tag !== tag && cell.added.some((entry) => entry.name === name && entry.binding.cell.v === HOLE)) {
        return true
      }
    }
    return false
  }

  private switchTag(tag: number | undefined): void {
    if (this.appliedTag === tag) return
    for (let i = this.appliedPrev.length - 1; i >= 0; i--) {
      const [name, previous] = this.appliedPrev[i]!
      if (previous === undefined) this.ctx.globalScope.delete(name)
      else this.ctx.globalScope.set(name, previous)
    }
    this.appliedPrev.length = 0
    this.appliedTag = tag
    const cell = tag === undefined ? undefined : this.active.get(tag)
    this.ctx.logs = cell?.logs ?? this.idleLogs
    this.run.id = cell?.runId ?? this.baseRunId
    if (cell === undefined) return
    this.ctx.vm.currentCell = cell.currentCell
    for (const [name, binding] of cell.bindings) {
      this.appliedPrev.push([name, this.ctx.globalScope.get(name)])
      this.ctx.globalScope.set(name, binding)
    }
  }

  static create<R>(setup: Setup<R>, options?: SessionOptions): CellSession<R> {
    const run = { id: options?.runId ?? crypto.randomUUID(), metadata: null as Json }
    const hostNames = new Set<string>()
    const typescript = options?.typescript ?? setup.typescript
    const session = new CellSession(
      setup,
      run,
      instantiate(setup, run, options?.bindings, true, hostNames),
      hostNames,
      options?.store,
      typescript,
    )
    session.bindGlobalObject()
    return session
  }

  /**
   * Makes the session's global object (`Options.globalObject`) its `const` binding, saved with the session. A binding of
   * that name a restored session already has becomes it when it holds a plain object; an unloaded one is checked when
   * the VM loads it. A state whose header names the global object (`saved`) must have that binding; only one saved
   * before the header recorded it (or without the option) gets a new object.
   */
  private bindGlobalObject(saved = false): void {
    const option = this.setup.globalObject
    if (option === undefined) return
    if (this.hostNames.has(option.name) || this.ctx.globalScope.has(option.name)) {
      throw new RangeError(`globalObject.name '${option.name}' is already a global: a host global or a binding.`)
    }
    const existing = this.bindingsMap.get(option.name)
    if (existing === undefined) {
      if (saved) throw missingGlobalObject(option.name)
      const cell = new Cell(fromJson(this.ctx, option.properties))
      this.bindingsMap.set(option.name, { kind: "const", cell, cellId: "cell-0", lastCell: 0, lastUsedCell: 0 })
      this.ctx.vm.globalCell = cell
      return
    }
    if (!(existing.cell.v instanceof UnloadedCell) && !isPlainObject(existing.cell.v)) {
      throw new SnapshotError(`The session's '${option.name}' binding can't be the global object: it isn't a plain object.`)
    }
    existing.kind = "const"
    this.ctx.vm.globalCell = existing.cell
  }

  private static openSnapshot<R>(
    setup: Setup<R>,
    saved: Snapshot | Uint8Array | unknown,
    options: RestoreSessionOptions | undefined,
    allowSuspended: boolean,
  ) {
    const state = saved instanceof Uint8Array ? fromBytes(saved) : saved
    const saw = header(state)
    if (saw.session === undefined) {
      throw new SnapshotError("This state is a suspended run; resume it with runtime.resume().")
    }
    if (allowSuspended && !saw.session.suspended) {
      throw new SnapshotError("This session snapshot is idle; restore it with runtime.experimental.restore().")
    }
    const resumed: Setup<R> = {
      ...setup,
      limits: {
        timeoutMs: saw.limits.timeoutMs ?? undefined,
        maxOutputBytes: saw.limits.maxOutputBytes ?? undefined,
        maxValueDepth: saw.limits.maxValueDepth,
      },
      globalObject: savedGlobalObject(setup, saw),
    }
    const run = { id: saw.runId, metadata: saw.metadata }
    const hostNames = new Set<string>()
    const ctx = instantiate(resumed, run, undefined, true, hostNames)
    const freshGlobals = allowSuspended ? undefined : new Map(ctx.globalScope)
    const typescript = options?.typescript ?? setup.typescript
    const session = new CellSession(resumed, run, ctx, hostNames, options?.store, typescript)
    const pending = allowSuspended ? new Map<string, unknown>() : undefined
    const snapshot = ctx.vm.restore(state, {
      parse: parseSavedSource,
      interruption: () => new Interruption(),
      session: {
        bindings: session.bindingsMap,
        orphans: session.orphans,
        hasStore: options?.store !== undefined,
        ...(allowSuspended ? { pending, allowSuspended: true } : {}),
      },
    })
    for (const source of snapshot.header.sources) {
      session.sources.set(source.id, {
        id: source.id,
        code: source.code,
        textHash: source.hash,
        outer: source.outer!,
        ...(source.typescript ? { typescript: true as const } : {}),
      })
    }
    session.nextSource = snapshot.header.session!.nextSource
    // Keys recorded by a version that saves the global object in the header. A state without it was last saved by a
    // version that doesn't keep them up to date (it may have loaded and changed the object since), so they're dropped
    // before anything reads or saves them; the object is loaded for a miss instead.
    if (saw.globalObject === undefined) for (const binding of session.bindingsMap.values()) delete binding.globalKeys
    session.bindGlobalObject(saw.globalObject !== undefined)
    return { session, ctx, hostNames, freshGlobals, pending }
  }

  static restore<R>(setup: Setup<R>, saved: Snapshot | Uint8Array | unknown, options?: RestoreSessionOptions): CellSession<R> {
    try {
      const { session, ctx, hostNames, freshGlobals } = CellSession.openSnapshot(setup, saved, options, false)
      // Re-bind the restoring runtime's host globals (which win over saved session bindings, matching Interpreter.attach)
      // and restore any built-in previously shadowed by a host global that this runtime no longer defines.
      for (const [name, binding] of freshGlobals!) {
        if (hostNames.has(name) || !ctx.globalScope.has(name)) ctx.globalScope.set(name, binding)
      }
      return session
    } catch (error) {
      throw error instanceof SnapshotError ? error : new SnapshotError(String(error))
    }
  }

  static resume<R>(
    setup: Setup<R>,
    saved: Snapshot | Uint8Array | unknown,
    options?: RestoreSessionOptions,
  ): {
    readonly session: CellSession<R>
    readonly program: CellProgramHandle
    readonly programs: ReadonlyArray<{ readonly runId: string; readonly program: CellProgramHandle }>
  } {
    try {
      const { session, ctx, pending } = CellSession.openSnapshot(setup, saved, options, true)
      checkDurableCalls(ctx)
      session.nextTag = pending!.get("nextTag") as number
      const savedActiveTag = pending!.get("activeTag") as number | undefined
      const programs = (pending!.get("cells") as ReadonlyArray<EncodedPendingCell>).map((item) => {
        const cell = makeLiveCell({
          ...item,
          added: item.added.map((entry) => ({ ...entry })),
          rekinded: item.rekinded.map((entry) => ({ ...entry })),
          cells: [...item.cells],
          bindings: item.bindings.map(([name, binding]) => [name, binding] as const),
          logs: [...item.logs],
          activeBefore: item.activeMs,
        })
        session.active.set(cell.tag, cell)
        return { runId: cell.runId, program: session.programHandle(cell, () => cell) }
      })
      if (savedActiveTag !== undefined) ctx.vm.setActiveTag(savedActiveTag)
      return { session, program: programs[0]!.program, programs }
    } catch (error) {
      throw error instanceof SnapshotError ? error : new SnapshotError(String(error))
    }
  }

  /** Evaluates one cell against this session's persistent top-level bindings. */
  async runCell(code: string, options?: ProgramOptions & RunOptions): Promise<Result> {
    return finishExecution(this.cellProgram(code, options).run(options))
  }

  /** Returns a one-shot suspendable program that executes one cell against this session's bindings. */
  cellProgram(code: string, options?: ProgramOptions): CellProgramHandle {
    return this.programHandle(undefined, (stop) => {
      if (this.suspended) {
        throw new Error("This session was suspended; resume its snapshot with runtime.experimental.resume().")
      }
      if (this.unloading) throw new Error("The session can't run a cell while unloading bindings.")
      return this.prepareCell(code, options, stop)
    })
  }

  private programHandle(
    resumed: LiveCell | undefined,
    resolveCell: (stop: (() => void) | undefined) => PrepareOutcome,
  ): CellProgramHandle {
    let claimed = false
    let cell = resumed
    let immediate: Outcome | undefined
    const ready = Promise.withResolvers<void>()
    ready.promise.catch(() => {})
    return {
      run: async (runOptions?: RunOptions): Promise<Outcome> => {
        if (claimed) throw new Error("A program runs once; make another with runtime.program or runtime.resume.")
        claimed = true
        if (cell?.done) {
          ready.resolve()
          return cell.settled.promise
        }
        if (runOptions?.signal?.aborted) {
          if (cell !== undefined) {
            ready.resolve()
            await this.settleCell(cell, { kind: "interrupt" }, true)
          } else {
            ready.reject(new SuspendError({ message: "The program didn't start.", running: [] }))
          }
          throw new Interrupted()
        }
        // The cell's time starts now: loading the bindings it redeclares counts toward its `timeoutMs`.
        const startedAt = Date.now()
        const timeoutMs = this.setup.limits.timeoutMs
        const signal = runOptions?.signal
        const deadline = timeoutMs === undefined ? undefined : startedAt + timeoutMs
        // Checked once the bindings are loaded, right before the cell starts: loading may have used up its time.
        const stop = () => {
          if (signal?.aborted) throw new Interrupted()
          if (deadline !== undefined && Date.now() >= deadline) throw new PreparationTimeout()
        }
        let loaded: ReadonlySet<string> | undefined
        let target: PrepareOutcome
        try {
          while (true) {
            try {
              target = resolveCell(loaded === undefined ? undefined : stop)
            } catch (error) {
              if (!(error instanceof PreparationTimeout)) throw error
              target = timedOut(timeoutMs!, this.run.metadata)
              break
            }
            if (!("unloaded" in target)) break
            // Preparing again after loading found a group still unloaded: loading it again would change nothing.
            const again = target.unloaded.find((unloaded) => loaded?.has(unloaded.key))
            if (again !== undefined) throw stillUnloaded(again)
            loaded = new Set(target.unloaded.map((unloaded) => unloaded.key))
            this.preparingFaults++
            try {
              await this.loadGroups(target.unloaded, target.currentCell, signal, deadline)
            } catch (error) {
              if (this.active.size === 0 && this.preparingFaults === 1) {
                this.faultEpoch++
                this.inflightFaults.clear()
              }
              if (error instanceof Interrupted || error instanceof SnapshotError) throw error
              target =
                error instanceof PreparationTimeout
                  ? timedOut(timeoutMs!, this.run.metadata)
                  : { ok: false, error: normalizeError(error), metadata: this.run.metadata }
              break
            } finally {
              this.preparingFaults--
            }
          }
        } catch (error) {
          ready.reject(new SuspendError({ message: "The program didn't start.", running: [] }))
          throw error
        }
        if (!("tag" in target)) {
          immediate = this.bound(target)
          ready.resolve()
          return immediate
        }
        cell = target
        this.active.set(cell.tag, cell)
        this.attachCell(cell, runOptions, startedAt)
        ready.resolve()
        const driver = this.ensureDriver()
        if (resumed !== undefined) driver.resume(cell.tag)
        else driver.poke()
        try {
          return await cell.settled.promise
        } finally {
          this.clearCellHooks(cell)
        }
      },
      suspend: async (maxBytes?: number): Promise<Outcome> => {
        checkMaxBytes(maxBytes)
        await ready.promise
        if (immediate !== undefined) return immediate
        if (cell?.done) return cell.settled.promise
        return this.suspend(maxBytes === undefined ? undefined : { maxBytes })
      },
    }
  }

  /**
   * Loads the groups a cell redeclares, `LOAD_BATCH` at a time. Between batches the event loop runs and the cell's
   * abort signal and deadline are checked, so neither a store that answers at once nor one that never answers holds the
   * cell past them. A store's synchronous throw joins the batch's promise like a rejection, so every failure is observed.
   */
  private async loadGroups(
    groups: ReadonlyArray<UnloadedCell>,
    currentCell: number,
    signal: AbortSignal | undefined,
    deadline: number | undefined,
  ): Promise<void> {
    const epoch = this.faultEpoch
    const reads: Array<readonly [string, Promise<void>]> = []
    try {
      for (let start = 0; start < groups.length; start += LOAD_BATCH) {
        // Preparing the cell (parsing and compiling it) or the last batch may have used up its time.
        if (signal?.aborted) throw new Interrupted()
        if (deadline !== undefined && Date.now() >= deadline) throw new PreparationTimeout()
        const batch = groups.slice(start, start + LOAD_BATCH).map((group) => {
          try {
            const read = this.faultIn(group, epoch, currentCell)
            if (read === undefined) return Promise.resolve()
            reads.push([group.key, read])
            return read
          } catch (error) {
            return Promise.reject(error)
          }
        })
        await raceStop(Promise.all(batch).then(() => {}), signal, deadline)
        // A store that answers in microtasks never lets the event loop run: let it, so timers and aborts fire.
        await yieldToHost()
      }
    } catch (error) {
      // Reads this cell gave up on, such as one that never settles, must not be joined by a later fault, which would
      // wait on them too: drop them, so the next fault reads the store again. One a running cell already joined keeps
      // that waiter; a read that settles later and finds its group still unloaded loads it.
      for (const [key, read] of reads) if (this.inflightFaults.get(key) === read) this.inflightFaults.delete(key)
      throw error
    }
  }

  private prepareCell(code: string, options: ProgramOptions | undefined, stop: (() => void) | undefined): PrepareOutcome {
    const ctx = this.ctx
    const failed = (error: Diagnostic): Result => ({ ok: false, error, metadata: this.run.metadata })
    if (code.trim().length === 0) return failed({ kind: "ParseError", message: "Code cannot be empty." })
    const id = nextCellId(ctx, this.nextSource)
    const typescript = options?.typescript ?? this.typescript
    const parsed = parseSource(code, id.name, typescript)
    if (!parsed.ok) return failed(parsed.error)
    try {
      const cellBindings = buildCellBindings(ctx, this.hostNames, options?.bindings)
      const cellBindingNames = cellBindings.length === 0 ? undefined : new Set(cellBindings.map(([name]) => name))
      const compileOuter =
        cellBindingNames !== undefined && cellBindings.some(([name]) => this.bindingsMap.has(name))
          ? new Map([...this.bindingsMap].filter(([name]) => !cellBindingNames.has(name)))
          : this.bindingsMap
      const compiled = compileCell(parsed.source, compileOuter)
      for (const name of compiled.declarations.keys()) {
        if (this.hostNames.has(name)) {
          return failed({
            kind: "ParseError",
            message: `Cannot declare top-level '${name}' because it is a host global.`,
          })
        }
        if (name === this.setup.globalObject?.name) {
          return failed({
            kind: "ParseError",
            message: `Cannot declare top-level '${name}' because it is the global object.`,
          })
        }
        if (cellBindingNames?.has(name)) {
          return failed({
            kind: "ParseError",
            message: `Cannot declare top-level '${name}' because it is a cell binding.`,
          })
        }
      }
      // Load any unloaded binding before replacing it so live closures never hold a detached UnloadedCell. The caller
      // loads them all (`loadGroups`), then prepares the cell again against the bindings as they are then.
      const unloaded = [
        ...new Set(
          [...compiled.declarations].flatMap(([name, kind]) => {
            const existing = this.bindingsMap.get(name)
            if (existing === undefined || (isHoistedKind(existing.kind) && isHoistedKind(kind))) return []
            return existing.cell.v instanceof UnloadedCell ? [existing.cell.v] : []
          }),
        ),
      ]
      if (unloaded.length > 0) return { unloaded, currentCell: id.counter }
      const textHash = hash(code)
      // The last check before the cell changes any binding or starts: after every expensive step of preparing it.
      stop?.()
      const added: Array<AddedEntry> = []
      const rekinded: Array<RekindedEntry> = []
      for (const [name, kind] of compiled.declarations) {
        const existing = this.bindingsMap.get(name)
        if (existing !== undefined && isHoistedKind(existing.kind) && isHoistedKind(kind)) {
          if (existing.kind !== kind) {
            const prev = existing.cell.v
            rekinded.push(
              prev instanceof UnloadedCell
                ? { name, binding: existing, prevKind: existing.kind, prevUnloadedKey: prev.key }
                : { name, binding: existing, prevKind: existing.kind, prevValue: prev },
            )
            existing.kind = kind
          }
          continue
        }
        const orphan = existing === undefined ? this.takeOrphan(name, kind) : undefined
        if (orphan !== undefined && kind === "var") orphan.v = undefined
        const binding: SavedCellBinding = {
          kind,
          cell: orphan ?? new Cell(kind === "var" ? undefined : HOLE),
          cellId: id.name,
          lastCell: id.counter,
          lastUsedCell: id.counter,
        }
        this.bindingsMap.set(name, binding)
        added.push({ name, binding, prev: existing })
      }
      const cells = compiled.codes[0]!.upvalNames.map((name) => {
        const binding = this.bindingsMap.get(name)!
        binding.lastCell = id.counter
        return binding.cell
      })
      const tag = this.nextTag++
      const runId = options?.runId ?? this.baseRunId
      this.nextSource = id.counter
      this.sources.set(id.name, {
        id: id.name,
        code,
        textHash,
        outer: compiled.outer,
        ...(typescript ? { typescript: true as const } : {}),
      })
      ctx.vm.hosts.cellRunIds.set(tag, runId)
      ctx.vm.hosts.cellNextIds.set(tag, 0)
      ctx.vm.startCell(tag, parsed.source, compiled.codes, cells)
      return makeLiveCell({
        tag,
        runId,
        currentCell: id.counter,
        added,
        rekinded,
        cells,
        bindings: cellBindings,
        logs: [],
        activeBefore: 0,
      })
    } catch (error) {
      if (error instanceof Interrupted || error instanceof SnapshotError || error instanceof PreparationTimeout) throw error
      return failed(normalizeError(error))
    }
  }

  private attachCell(cell: LiveCell, options: RunOptions | undefined, startedAt: number): void {
    cell.attached = true
    cell.context = options?.context
    cell.signal = options?.signal
    cell.startedAt = startedAt
    const timeoutMs = this.setup.limits.timeoutMs
    if (timeoutMs !== undefined) {
      const left = timeoutMs - cell.activeBefore - (Date.now() - startedAt)
      cell.timer = setTimeout(() => void this.settleCell(cell, { kind: "timeout" }, true), Math.max(0, left))
    }
    if (options?.signal !== undefined) {
      cell.onAbort = () => void this.settleCell(cell, { kind: "interrupt" }, true)
      options.signal.addEventListener("abort", cell.onAbort, { once: true })
    }
  }

  private clearCellHooks(cell: LiveCell): void {
    if (cell.timer !== undefined) clearTimeout(cell.timer)
    cell.timer = undefined
    if (cell.signal !== undefined && cell.onAbort !== undefined) {
      cell.signal.removeEventListener("abort", cell.onAbort)
      cell.onAbort = undefined
    }
  }

  private ensureDriver(): Driver {
    if (this.driver !== undefined && !this.driver.finished) return this.driver
    if (this.ctx.vm.frames.length === 0) this.ctx.vm.fireTimers(Date.now())
    const epoch = this.faultEpoch
    const onFault =
      this.store === undefined
        ? undefined
        : (unloaded: UnloadedCell) => {
            const cell = this.ctx.vm.activeTag === undefined ? undefined : this.active.get(this.ctx.vm.activeTag)
            if (cell === undefined || cell.done || cell.signal?.aborted) throw new Interrupted()
            return this.faultIn(unloaded, epoch, cell.currentCell)
          }
    const driver = new Driver(this.ctx.vm, undefined, true, onFault, {
      contextFor: (tag) => {
        const cell = tag === undefined ? undefined : this.active.get(tag)
        this.run.id = cell?.runId ?? this.baseRunId
        return cell?.context
      },
      restoreContext: () => {
        const cell = this.appliedTag === undefined ? undefined : this.active.get(this.appliedTag)
        this.run.id = cell?.runId ?? this.baseRunId
      },
      canLaunch: (tag) => {
        if (tag === undefined) return true
        const cell = this.active.get(tag)
        return cell !== undefined && cell.attached && !cell.done
      },
      onCellDone: (tag, completion) => {
        const cell = this.active.get(tag)
        if (cell !== undefined) void this.settleCell(cell, { kind: "done", completion }, false)
        return this.hasLiveCells()
      },
      onCellFaultError: (tag, error) => {
        const cell = tag === undefined ? undefined : this.active.get(tag)
        if (cell === undefined) return false
        if (cell.done) this.ctx.vm.cancelCell(tag!)
        else void this.settleCell(cell, { kind: "error", error }, true, true)
        return this.hasLiveCells()
      },
      onCellInterrupted: (tag) => {
        const cell = this.active.get(tag)
        if (cell !== undefined) void this.settleCell(cell, { kind: "interrupt" }, true)
        return this.hasLiveCells()
      },
      onStuck: (node) => {
        for (const cell of this.active.values()) if (!cell.done && !cell.attached) return "wait"
        const error = new PendingThrow(
          "Error",
          "The program is waiting on a promise that can never settle: nothing else is running, so nothing can resolve it. There are no timers or sleep, so don't wait or poll inside a program.",
          node,
        )
        for (const cell of [...this.active.values()]) {
          if (!cell.done) void this.settleCell(cell, { kind: "done", completion: { ok: false, error } }, false)
        }
        return "stop"
      },
    })
    this.driver = driver
    void driver
      .run()
      .catch((error) => {
        for (const cell of [...this.active.values()]) {
          if (!cell.done) void this.settleCell(cell, { kind: "error", error }, true)
        }
      })
      .finally(() => {
        if (this.driver !== driver) return
        this.driver = undefined
        if (this.hasLiveCells() && !this.suspended) this.ensureDriver()
      })
    return driver
  }

  private async settleCell(
    cell: LiveCell,
    reason:
      | { readonly kind: "done"; readonly completion: Completion }
      | { readonly kind: "timeout" }
      | { readonly kind: "interrupt" }
      | { readonly kind: "error"; readonly error: unknown },
    signalDriver: boolean,
    clearFrameNow = false,
  ): Promise<void> {
    if (cell.done) return
    cell.done = true
    this.clearCellHooks(cell)
    const driver = this.driver
    this.stoppingCount++
    try {
      if (clearFrameNow && this.ctx.vm.activeTag === cell.tag && this.ctx.vm.frames.length > 0) {
        this.ctx.vm.cancelCell(cell.tag)
      }
      if (driver !== undefined) {
        if (signalDriver) {
          if (!this.hasLiveCells()) driver.cancel()
          else driver.poke()
        }
        await driver.interruptTag(cell.tag)
      }
      if (this.suspended) return
      const logs = cell.logs.length > 0 ? { logs: [...cell.logs] } : {}
      const metadata = this.run.metadata
      const fail = (error: Diagnostic) => {
        this.cleanupCell(cell, false)
        cell.settled.resolve(this.bound({ ok: false, error, ...logs, metadata }))
      }
      if (reason.kind === "interrupt") {
        this.cleanupCell(cell, false)
        return cell.settled.reject(new Interrupted())
      }
      if (reason.kind === "timeout") {
        return fail({ kind: "TimeoutExceeded", message: `Execution timed out after ${this.setup.limits.timeoutMs!}ms.` })
      }
      if (reason.kind === "error") {
        this.cleanupCell(cell, false)
        if (reason.error instanceof Interrupted || reason.error instanceof SnapshotError) {
          return cell.settled.reject(reason.error)
        }
        return cell.settled.resolve(this.bound({ ok: false, error: normalizeError(reason.error), ...logs, metadata }))
      }
      const completion = reason.completion
      if (!completion.ok) {
        this.cleanupCell(cell, false)
        if (completion.error instanceof Interruption) return cell.settled.reject(new Interrupted())
        return cell.settled.resolve(this.bound({ ok: false, error: normalizeError(completion.error), ...logs, metadata }))
      }
      const warnings = this.ctx.vm.diagnosticsFor(cell.tag)
      this.cleanupCell(cell, true)
      cell.settled.resolve(
        this.bound({
          ok: true,
          value: (completion.value as Json | undefined) ?? null,
          ...(warnings.length > 0 ? { warnings } : {}),
          ...logs,
          metadata,
        }),
      )
    } finally {
      this.stoppingCount--
    }
  }

  private cleanupCell(cell: LiveCell, succeeded: boolean): void {
    if (!succeeded) {
      for (const item of cell.rekinded) {
        if (item.name === this.setup.globalObject?.name) continue
        const binding = this.bindingsMap.get(item.name)
        if (binding !== item.binding) continue
        const cur = binding.cell.v
        const unchanged =
          item.prevUnloadedKey !== undefined
            ? cur instanceof UnloadedCell && cur.key === item.prevUnloadedKey
            : cur === item.prevValue
        if (unchanged) binding.kind = item.prevKind
      }
    }
    this.active.delete(cell.tag)
    for (const entry of cell.added) {
      const uninitialized =
        entry.binding.cell.v === HOLE ||
        (!succeeded && entry.prev !== undefined && entry.binding.kind === "var" && entry.binding.cell.v === undefined)
      if (!uninitialized) continue
      if (this.bindingsMap.get(entry.name) === entry.binding) {
        if (entry.prev !== undefined) {
          this.bindingsMap.set(entry.name, entry.prev)
        } else {
          this.bindingsMap.delete(entry.name)
          const orphans = this.orphans.get(entry.name) ?? new Map<CellBindingKind, Cell>()
          orphans.set(entry.binding.kind, entry.binding.cell)
          this.orphans.set(entry.name, orphans)
        }
        continue
      }
      // Splice this uninitialized entry out of any newer active cell's rollback chain so it cannot restore a dead HOLE.
      for (const other of this.active.values()) {
        for (const candidate of other.added) {
          if (candidate.name === entry.name && candidate.prev === entry.binding) {
            candidate.prev = entry.prev
          }
        }
      }
    }
    for (const binding of this.bindingsMap.values()) {
      if (binding.cell.v instanceof UnloadedCell) continue
      delete binding.summary
      delete binding.globalKeys
    }
    this.ctx.vm.cancelCell(cell.tag)
    if (this.active.size === 0) {
      // Loads still in flight belong to the old epoch and fail once they settle: later cells start their own.
      if (this.preparingFaults === 0) {
        this.faultEpoch++
        this.inflightFaults.clear()
      }
      this.ctx.vm.finishCell()
      this.idleLogs.length = 0
      this.ctx.logs = this.idleLogs
      this.run.id = this.baseRunId
    } else if (this.hasLiveCells()) {
      this.driver?.poke()
    }
  }

  private bound(result: Result): Result {
    const maxOutputBytes = this.setup.limits.maxOutputBytes
    return maxOutputBytes === undefined ? result : boundOutput(result, maxOutputBytes)
  }

  /**
   * Suspends all currently running cells in this session into a single snapshot. Every active cell's `run()` resolves
   * with the same `Suspended` outcome. Throws `SuspendError` when idle, already suspended, while a non-suspendable
   * host call is in progress, or when the state exceeds `options.maxBytes`.
   */
  async suspend(options?: SuspendOptions): Promise<Suspended> {
    checkMaxBytes(options?.maxBytes)
    if (this.suspended) {
      throw new SuspendError({
        message: "This session was already suspended; resume its snapshot with runtime.experimental.resume().",
        running: [],
      })
    }
    if (this.stoppingCount > 0 || this.preparingFaults > 0) {
      throw new SuspendError({
        message:
          this.stoppingCount > 0
            ? "The session can't be suspended while a finished cell is still stopping its host work."
            : "The session can't be suspended while a cell is loading unloaded bindings.",
        running: [],
      })
    }
    const live = [...this.active.values()].filter((cell) => !cell.done)
    if (live.length === 0) {
      throw new SuspendError({
        message: "No cell is running in this session; use session.save() to snapshot an idle session.",
        running: [],
      })
    }
    const vm = this.ctx.vm
    const prevActiveTag = vm.activeTag
    vm.setActiveTag(undefined)
    for (const binding of this.bindingsMap.values()) binding.lastUsedCell = lastUsed(binding)
    const now = Date.now()
    const saved = captureSuspended(vm, this.setup.limits, {
      label: "session",
      activeMs: live.reduce((max, c) => Math.max(max, c.activeBefore + (c.attached ? now - c.startedAt : 0)), 0),
      metadata: this.run.metadata,
      maxBytes: options?.maxBytes,
      session: {
        bindings: this.bindingsMap,
        orphans: this.orphans,
        sources: this.sources,
        nextSource: this.nextSource,
        pending: encodePendingCells(this.nextTag, prevActiveTag, live, now),
        runIds: [...new Set(live.map((cell) => cell.runId))],
      },
    })
    if (saved instanceof SuspendError) {
      vm.setActiveTag(prevActiveTag)
      throw saved
    }
    this.suspended = true
    this.faultEpoch++
    this.inflightFaults.clear()
    for (const cell of live) {
      this.clearCellHooks(cell)
      cell.done = true
    }
    const driver = this.driver
    driver?.detach()
    if (driver !== undefined) await driver.interrupt()
    for (const cell of live) cell.settled.resolve(saved)
    this.active.clear()
    return saved
  }

  /**
   * Moves cold top-level bindings to `store` and frees them from memory. Omit `names` to unload all eligible
   * loaded bindings. Also drops live cell source ASTs/bytecode no longer reachable from remaining loaded bindings.
   */
  async unload(names?: ReadonlyArray<string>): Promise<UnloadResult> {
    return this.whileUnloading(async () => {
      const plan = planUnload(this.ctx.vm, this.bindingsMap, this.orphans, names ?? [...this.bindingsMap.keys()])
      const skipped = [...plan.skipped]
      const unloaded: Array<string> = []
      const keys: Array<string> = []
      const index = plan.islands.length > 0 ? islandIndex(this.ctx.vm, this.bindingsMap, this.orphans) : undefined
      for (const island of plan.islands) {
        const stored = await this.storeIsland(island, index!)
        if (stored === undefined) {
          skipped.push(...island)
          continue
        }
        unloaded.push(...island)
        keys.push(stored.key)
      }
      this.dropUnusedSources(liveSourceIds(this.ctx.vm, this.bindingsMap))
      return { unloaded, skipped, keys }
    })
  }

  /**
   * Moves idle groups of bindings that share state to `store`: those no cell used in the latest `idleCells` cells,
   * estimated at `minBytes` or more. Skips the work when no binding went idle since the last call, and retries a
   * group kept for sharing state with a used binding only once that binding goes idle too.
   */
  async trim(options?: TrimOptions): Promise<TrimResult> {
    return this.whileUnloading(async () => {
      const all = options?.all === true
      const idleCells = options?.idleCells ?? 1
      const minBytes = options?.minBytes ?? 16 * 1024
      const idle: Array<string> = []
      const fresh: Array<string> = []
      for (const [name, binding] of this.bindingsMap) {
        if (binding.cell.v === HOLE || binding.cell.v instanceof UnloadedCell) continue
        const used = lastUsed(binding)
        if (!all && used > this.nextSource - idleCells) continue
        idle.push(name)
        if (this.trimmed.get(name) !== used) fresh.push(name)
        this.trimmed.set(name, used)
      }
      const sizes = new Map<string, number>()
      const sizeOfGroup = (names: ReadonlyArray<string>) =>
        names.reduce((sum, name) => {
          const size = sizes.get(name) ?? bytesOf(this.bindingsMap.get(name)!.cell.v as Value)
          sizes.set(name, size)
          return sum + size
        }, 0)
      const reloads = this.reloads
      this.reloads = 0
      const due =
        all || fresh.some((name) => this.trimPinners.has(name)) || (fresh.length > 0 && sizeOfGroup(fresh) >= minBytes)
      if (!due) return { unloaded: [], skipped: [], reloads }
      const plan = planUnload(this.ctx.vm, this.bindingsMap, this.orphans, idle)
      this.trimPinners = new Set(plan.pinned.flatMap((group) => [...group.by]))
      const islands = all ? plan.islands : plan.islands.filter((island) => sizeOfGroup(island) >= minBytes)
      const index = islands.length > 0 ? islandIndex(this.ctx.vm, this.bindingsMap, this.orphans) : undefined
      const unloaded: Array<{ readonly names: ReadonlyArray<string>; readonly bytes: number }> = []
      for (const names of islands) {
        const stored = await this.storeIsland(names, index!)
        if (stored !== undefined) unloaded.push({ names, bytes: stored.bytes })
      }
      if (unloaded.length > 0) this.dropUnusedSources(liveSourceIds(this.ctx.vm, this.bindingsMap))
      const skipped = plan.pinned
        .filter((group) => group.by.size > 0)
        .map((group) => ({ names: group.names, sharedWith: [...group.by] }))
      return { unloaded, skipped, reloads }
    })
  }

  private async whileUnloading<A>(work: () => Promise<A>): Promise<A> {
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
    this.unloading = true
    try {
      return await work()
    } catch (error) {
      if (error instanceof SuspendError) throw error
      throw new SuspendError({
        message: `Failed to unload session bindings: ${error instanceof Error ? error.message : String(error)}`,
        running: [],
      })
    } finally {
      this.unloading = false
    }
  }

  private async storeIsland(
    island: ReadonlyArray<string>,
    index: IslandIndex,
  ): Promise<{ readonly key: string; readonly bytes: number } | undefined> {
    const bytes = captureIsland(this.ctx.vm, {
      island,
      bindings: this.bindingsMap,
      orphans: this.orphans,
      sources: this.sources,
      index,
    })
    if (bytes === undefined) return undefined
    const putResult = this.store!.put(bytes)
    const key = putResult instanceof Promise ? await putResult : putResult
    if (typeof key !== "string" || key.length === 0) {
      throw new SuspendError({ message: "SessionStore.put() must return a non-empty string key.", running: [] })
    }
    const token = new UnloadedCell(key, [...island])
    for (const name of island) {
      const entry = this.bindingsMap.get(name)!
      entry.summary = summarize(entry.cell.v as Value)
      // The global object's own keys, so a name it doesn't have resolves without loading it (`Vm.mayHaveGlobal`).
      // Nothing can change it until it's loaded again, which drops them.
      if (name === this.setup.globalObject?.name) {
        entry.globalKeys = ownKeys(entry.cell.v as Obj).filter((key) => typeof key === "string")
      }
      entry.cell.v = token
    }
    this.ctx.vm.unloadedCount += island.length
    return { key, bytes: bytes.byteLength }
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
    for (const binding of this.bindingsMap.values()) binding.lastUsedCell = lastUsed(binding)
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

  /** Bounded summary of initialized top-level bindings. Never invokes getters or reads `store`. */
  bindings(): ReadonlyArray<SessionBinding> {
    const entries: Array<SessionBinding> = []
    for (const [name, binding] of this.bindingsMap) {
      if (binding.cell.v === HOLE) continue
      if (binding.cell.v instanceof UnloadedCell) {
        const info = binding.summary ?? { type: "unknown", sizeHint: 0, preview: "[unloaded]" }
        entries.push({
          name,
          kind: binding.kind,
          ...info,
          cellId: binding.cellId,
          lastCell: binding.lastCell,
          lastUsedCell: lastUsed(binding),
          loaded: false,
          storeKey: binding.cell.v.key,
        })
        continue
      }
      entries.push({
        name,
        kind: binding.kind,
        ...summarize(binding.cell.v as Value),
        cellId: binding.cellId,
        lastCell: binding.lastCell,
        lastUsedCell: lastUsed(binding),
        loaded: true,
      })
    }
    return entries
  }

  private faultIn(unloaded: UnloadedCell, epoch: number, currentCell: number): void | Promise<void> {
    if (this.suspended || this.faultEpoch !== epoch) throw new Interrupted()
    const existing = this.inflightFaults.get(unloaded.key)
    if (existing !== undefined) return existing
    const apply = (bytes: Uint8Array) => {
      if (this.suspended || this.faultEpoch !== epoch) throw new Interrupted()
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
      const globalName = this.setup.globalObject?.name
      if (globalName !== undefined) {
        const idx = unloaded.names.indexOf(globalName)
        if (idx !== -1 && !isPlainObject(values[idx])) {
          throw new SnapshotError(
            `The session's '${globalName}' binding can't be the global object: it isn't a plain object.`,
          )
        }
      }
      this.reloads++
      for (let i = 0; i < unloaded.names.length; i++) {
        const entry = this.bindingsMap.get(unloaded.names[i]!)!
        if (entry.cell.v !== unloaded) continue
        this.ctx.vm.unloadedCount--
        entry.cell.v = values[i]
        delete entry.summary
        delete entry.globalKeys
        entry.lastCell = Math.max(entry.lastCell, currentCell)
      }
    }
    const result = this.store!.get(unloaded.key)
    if (!(result instanceof Promise)) return apply(result)
    const promise = result.then(apply).finally(() => {
      if (this.inflightFaults.get(unloaded.key) === promise) this.inflightFaults.delete(unloaded.key)
    })
    this.inflightFaults.set(unloaded.key, promise)
    return promise
  }

  private takeOrphan(name: string, kind: CellBindingKind): Cell | undefined {
    const map = this.orphans.get(name)
    if (map === undefined) return undefined
    const key = map.has(kind) ? kind : map.keys().next().value!
    const cell = map.get(key)!
    map.delete(key)
    if (map.size === 0) this.orphans.delete(name)
    return cell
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

const isHoistedKind = (kind: CellBindingKind): boolean => kind === "var" || kind === "function"

// The last use a save recorded, or a later one the binding's cell has seen since.
const lastUsed = (binding: SavedCellBinding): number =>
  Math.max(binding.lastUsedCell ?? binding.lastCell, binding.cell.used)

type PrepareOutcome =
  | LiveCell
  | Result
  | { readonly unloaded: ReadonlyArray<UnloadedCell>; readonly currentCell: number }

// How many groups a cell that redeclares unloaded bindings loads between yields to the event loop.
const LOAD_BATCH = 16

// A cell's `timeoutMs` passing while it waits on the store to load the bindings it redeclares.
class PreparationTimeout extends Error {}

const timedOut = (timeoutMs: number, metadata: Json): Result => ({
  ok: false,
  error: { kind: "TimeoutExceeded", message: `Execution timed out after ${timeoutMs}ms.` },
  metadata,
})

// Waits on `promise` unless `signal` aborts first (`Interrupted`) or `deadline` (a `Date.now()` time) passes first
// (`PreparationTimeout`).
const raceStop = (promise: Promise<void>, signal: AbortSignal | undefined, deadline?: number): Promise<void> => {
  promise.catch(() => {})
  if (signal === undefined && deadline === undefined) return promise
  if (signal?.aborted) return Promise.reject(new Interrupted())
  return new Promise((resolve, reject) => {
    // Whichever comes first settles it and removes the others, so no listener or timer outlives the wait.
    const settle = (outcome: () => void) => {
      signal?.removeEventListener("abort", onAbort)
      if (timer !== undefined) clearTimeout(timer)
      outcome()
    }
    const onAbort = () => settle(() => reject(new Interrupted()))
    const timer =
      deadline === undefined
        ? undefined
        : setTimeout(() => settle(() => reject(new PreparationTimeout())), Math.max(0, deadline - Date.now()))
    signal?.addEventListener("abort", onAbort, { once: true })
    promise.then(
      () => settle(resolve),
      (error) => settle(() => reject(error)),
    )
  })
}

type AddedEntry = {
  readonly name: string
  readonly binding: SavedCellBinding
  prev: SavedCellBinding | undefined
}

type RekindedEntry = {
  readonly name: string
  readonly binding: SavedCellBinding
  readonly prevKind: CellBindingKind
  readonly prevValue?: unknown
  readonly prevUnloadedKey?: string
}

type EncodedPendingCell = {
  readonly tag: number
  readonly runId: string
  readonly currentCell: number
  readonly activeMs: number
  readonly logs: ReadonlyArray<string>
  readonly added: ReadonlyArray<AddedEntry>
  readonly rekinded: ReadonlyArray<RekindedEntry>
  readonly cells: ReadonlyArray<Cell>
  readonly bindings: ReadonlyArray<readonly [string, Binding]>
}

type LiveCell = {
  readonly tag: number
  readonly runId: string
  readonly currentCell: number
  readonly added: Array<AddedEntry>
  readonly rekinded: Array<RekindedEntry>
  readonly cells: ReadonlyArray<Cell>
  readonly bindings: Array<readonly [string, Binding]>
  readonly logs: Array<string>
  readonly activeBefore: number
  startedAt: number
  attached: boolean
  context: unknown
  signal: AbortSignal | undefined
  timer: ReturnType<typeof setTimeout> | undefined
  onAbort: (() => void) | undefined
  done: boolean
  readonly settled: PromiseWithResolvers<Outcome>
}

const makeLiveCell = (init: Omit<LiveCell, "startedAt" | "attached" | "context" | "signal" | "timer" | "onAbort" | "done" | "settled">): LiveCell => {
  const settled = Promise.withResolvers<Outcome>()
  settled.promise.catch(() => {})
  return { ...init, startedAt: 0, attached: false, context: undefined, signal: undefined, timer: undefined, onAbort: undefined, done: false, settled }
}

const encodePendingCells = (
  nextTag: number,
  activeTag: number | undefined,
  cells: ReadonlyArray<LiveCell>,
  now: number,
): Map<string, unknown> =>
  new Map<string, unknown>([
    ["nextTag", nextTag],
    ["activeTag", activeTag],
    [
      "cells",
      cells.map(
        (cell): EncodedPendingCell => ({
          tag: cell.tag,
          runId: cell.runId,
          currentCell: cell.currentCell,
          activeMs: cell.activeBefore + (cell.attached ? now - cell.startedAt : 0),
          logs: [...cell.logs],
          added: cell.added.map((item) => ({ ...item })),
          rekinded: cell.rekinded.map((item) => ({ ...item })),
          cells: [...cell.cells],
          bindings: cell.bindings.map(([name, binding]) => [name, binding]),
        }),
      ),
    ],
  ])

const parseSavedSource = (code: string, id: string, typescript?: boolean) => {
  const parsed = parseSource(code, id, typescript === true)
  if (!parsed.ok) throw new SnapshotError(`A saved source no longer parses: ${parsed.error.message}`)
  return parsed.source
}

const nextCellId = (ctx: Interpreter<unknown>, current: number): { readonly counter: number; readonly name: string } => {
  let counter = current + 1
  while (ctx.sources.has(`cell-${counter}`)) counter++
  return { counter, name: `cell-${counter}` }
}

const buildCellBindings = (
  ctx: Interpreter<unknown>,
  hostNames: ReadonlySet<string>,
  bindings: Readonly<Record<string, Json>> | undefined,
): Array<readonly [string, Binding]> => {
  if (bindings === undefined) return []
  return Object.entries(bindings)
    .filter(([name]) => !hostNames.has(name))
    .map(([name, value]) => [name, { value: fromJson(ctx, value) }] as const)
}

const summarize = (value: Value): BindingSummary => {
  const type = value === null ? "null" : typeofValue(value)
  return { type, sizeHint: sizeOf(value), preview: previewOf(value, type) }
}

// How many values `measure` counts per binding, and how many entries of each object, so a huge graph costs no more
// than a small one.
const SIZE_BUDGET = 4096
const SIZE_SAMPLE = 64

const sizeOf = (value: Value): number => measure(value, (item, size) => (typeof item === "string" ? item.length : size))

// About what `value` takes in an unloaded group's encoded bytes: within 0.84-1.14x for 80 real bindings of 4 KB to
// 9 MB, lower for long numbers past an array's first entries and for non-ASCII text.
const bytesOf = (value: Value): number => measure(value, encodedBytes)

// What one value adds to its encoded record, given `ownSize` for an object, not counting the values it refers to.
const encodedBytes = (item: Value, size: number): number => {
  if (typeof item === "string") return item.length + 3
  if (typeof item === "number") return String(item).length + 1
  if (!(item instanceof Obj)) return 5
  if (item instanceof Arr) return 120 + size
  if (item instanceof MapObj) return 200 + 2 * size
  if (item instanceof SetObj) return 200 + size
  if (item instanceof ArrayBufferObj || item instanceof DataViewObj || item instanceof TypedArrayObj) return 100 + (size * 4) / 3
  return 70 + 4 * size
}

// Sums `cost` over the value and what its elements, entries and data properties reach, breadth first, without
// following prototypes or running getters. An object's first `SIZE_SAMPLE` entries stand for all of them, and counting
// stops after `SIZE_BUDGET` values, so for a big graph the result is an estimate.
const measure = (value: Value, cost: (item: Value, size: number) => number): number => {
  const seen = new Set<Obj>()
  const queue: Array<readonly [Value, number]> = [[value, 1]]
  let total = 0
  for (let at = 0; at < queue.length && at < SIZE_BUDGET; at++) {
    const [item, weight] = queue[at]!
    if (!(item instanceof Obj)) {
      total += cost(item, 0) * weight
      continue
    }
    if (seen.has(item)) continue
    seen.add(item)
    const size = ownSize(item)
    total += cost(item, size) * weight
    const sample = entries(item).take(SIZE_SAMPLE).toArray()
    const scale = sample.length < SIZE_SAMPLE ? weight : (weight * size) / SIZE_SAMPLE
    for (const entry of sample) for (const child of entry) if (queue.length < SIZE_BUDGET) queue.push([child, scale])
  }
  return Math.round(total)
}

const ownSize = (value: Obj): number => {
  if (value instanceof Arr) return value.items.length
  if (value instanceof MapObj) return value.map.size
  if (value instanceof SetObj) return value.set.size
  if (value instanceof ArrayBufferObj) return value.data.byteLength
  if (value instanceof DataViewObj) return value.view.byteLength
  if (value instanceof TypedArrayObj) return value.array.byteLength
  return value.props.size
}

function* entries(value: Obj): Generator<ReadonlyArray<Value>> {
  if (value instanceof Arr) return yield* value.items.values().map((item) => [item])
  if (value instanceof MapObj) return yield* value.map
  if (value instanceof SetObj) return yield* value.set.liveKeys().map((key) => [key])
  for (const slot of value.props.values()) if ("value" in slot) yield [slot.value]
}

const previewOf = (value: Value, type: string): string => {
  if (typeof value === "string") return JSON.stringify(value.slice(0, 80)) + (value.length > 80 ? "…" : "")
  if (value instanceof Obj) return `[${value.tag}]`
  if (typeof value === "bigint") return value < -(1n << 64n) || value >= 1n << 64n ? "[bigint]" : `${value}n`
  if (typeof value === "object" && value !== null) return `[${type}]`
  return String(value)
}
