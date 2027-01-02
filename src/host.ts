import type { Code } from "./code.js"
import { DurableFn, Fn } from "./runtime/contract.js"
import type { Interpreter } from "./runtime/interpreter.js"
import type { AstNode, Diagnostic } from "./runtime/model.js"
import { internalCode } from "./prelude/internal.js"
import { locate, traceFailure } from "./runtime/errors.js"
import { Arr, type PromiseObj, reads, type Value } from "./runtime/objects.js"
import { promiseLike } from "./runtime/promises.js"
import { type Completion, Prefetch } from "./runtime/signals.js"
import { HostCall, type HostPolicy, Resolving } from "./scheduler.js"
import { type FrameMode, Mode } from "./vm.js"

// The VM's side of host work: calls to host functions, the host calls they queue, and the blocking call
// a job may wait on.

/** What host calls need from the promise scheduler. */
export type Promises = {
  newPromise(): PromiseObj
  resolving(promise: PromiseObj, site?: AstNode): Resolving
  /** Unhandled rejections, in promise creation order. */
  diagnostics(): Array<Diagnostic>
}

/** A native's answer asking the VM to stop the job until the blocking host call it queued completes. */
export const BLOCK: unique symbol = Symbol("vm.block")
/** A host operation pushed an internal frame that produces its result. */
export const ENTERED: unique symbol = Symbol("vm.entered")

/** A `Prefetch`: the arguments hold program getters to run first, and then the call is made again (`$vmReplay`). */
export type HostResult = Value | typeof BLOCK | typeof ENTERED | Prefetch

/** What the VM gives host operations: its runtime, and a way to run an internal prelude function at the call. */
export type HostVm = {
  readonly ctx: Interpreter<unknown>
  /**
   * Runs an internal prelude function at the call `origin`; its result is the call's. In another `mode` than `CALLER`,
   * it settles `target`, and the call's result is `answer`: in `REJECT_ONLY` mode, a failure in it rejects `target`.
   */
  pushInternal(
    code: Code,
    args: ReadonlyArray<unknown>,
    origin: AstNode | undefined,
    mode?: FrameMode,
    target?: unknown,
    answer?: Value,
  ): unknown
}

/** Where a host function is, and how its calls are named and saved. */
export type HostTarget = {
  /** How the program names it in errors: for example `sleep` or `store.get`. */
  readonly label: string
  /** Where it is among the run's host globals, so a resumed run can find it again; none inside a result. */
  readonly path: ReadonlyArray<string> | undefined
  /** The host function whose `snapshot` hooks save the values this call returns, by label; see `Host.Snapshot`. */
  readonly owner: string | undefined
}

type Delivery = { readonly call: HostCall; readonly completion: Completion }

/** Visited nodes a native fast path may spend before it hands the work to the prelude walk, which slices. */
export const VISIT_BUDGET = 2048

/**
 * The host calls of one run: queued (written ahead, for the driver to start at the next stop), running, completed and
 * waiting in the inbox, and the blocking call the current job waits on. Ids count up in program order, and every call
 * of a host function takes one, so its key is `<runId>:<id>`.
 */
export class HostCalls {
  /** Names this run's host calls (`<runId>:<callId>`). */
  runId = ""
  /** Per-cell runIds and sequence counters when concurrent session cells share this VM. */
  readonly cellRunIds = new Map<number, string>()
  readonly cellNextIds = new Map<number, number>()
  queued: Array<HostCall> = []
  readonly running = new Map<number, HostCall>()
  readonly inbox: Array<Delivery> = []
  nextID = 0
  /** The blocking call the job on the stack waits on. */
  blocked: HostCall | undefined = undefined
  /** A completed blocking call's outcome, which continues the job on the stack before anything else runs. */
  input: { readonly call: HostCall; readonly completion: Completion } | undefined = undefined

  constructor(
    private readonly ctx: Interpreter<unknown>,
    readonly promises: Promises,
  ) {}

  /**
   * Calls a host function from the program, which reached it as `callee`. Its arguments cross to the host now. An
   * `async` or durable function's call is queued and the program gets its promise; a failure crossing rejects it. Any
   * other is called now: its value crosses back at once, a Promise it returned is a promise, and an Effect blocks the
   * job until it completes. When the runtime awaits promises in arguments and one hasn't fulfilled, the call waits for
   * them (see `wait`) first.
   */
  call(
    fn: Fn<unknown> | DurableFn<unknown>,
    values: Array<Value>,
    site: AstNode | undefined,
    target: HostTarget,
    callee: Value,
  ): HostResult {
    const hosts = this.ctx.hosts!
    const waiting: Array<PromiseObj> = []
    // The host functions that cross back among the arguments, when the function takes them.
    const back: Array<Function> | undefined = fn instanceof Fn && fn.takesFunctions ? [] : undefined
    // Program getters in the arguments run first, as program code, before anything else happens for the call: no
    // promise, no call id.
    const crossed = this.cross(values, target.label, waiting, back)
    const async = fn instanceof DurableFn || fn.type === "async"
    // An async call reads its getters in a frame that settles its promise, so a getter that throws rejects it.
    if (crossed instanceof Prefetch && async && reads.list === undefined) return this.read(crossed, callee, values, site)
    if (crossed instanceof Prefetch) return crossed
    if (async) {
      const resolving = this.promises.resolving(this.promises.newPromise(), site)
      if (!crossed.ok) {
        resolving.reject(crossed.error)
        return resolving.promise
      }
      if (waiting.length > 0) return this.wait(waiting, callee, values, site, resolving)
      const policy = fn instanceof DurableFn ? "durable" : idempotentCall(fn, crossed.args) ? "idempotent" : "async"
      const call = this.queue(target, policy, crossed.args, false, resolving, site)
      call.fn = fn
      call.holdsFunctions = back !== undefined && back.length > 0
      return resolving.promise
    }
    if (!crossed.ok) throw crossed.error
    const args = crossed.args
    if (waiting.length > 0) return this.wait(waiting, callee, values, site)
    const tag = this.ctx.vm.activeTag
    const id = this.nextID++
    const key = this.nextKey(tag, id)
    const result = hosts.invoke(fn, args, key, target.label)
    if (result.kind === "value") {
      const value = hosts.fromHost(result.value, target.label, target.owner)
      return fn.type === "sync-thenable" ? promiseLike(this.ctx, value) : value
    }
    if (result.kind === "pending") return this.pending(target, result.work, site, id, key, tag)
    const call = new HostCall(id, key, target, fn.type, [], true, undefined, site)
    call.tag = tag
    call.work = result.work
    this.queued.push(call)
    this.blocked = call
    return BLOCK
  }

  // Copies the arguments to the host, reading program getters ahead (see `withReads`): a Prefetch while some are
  // still to run, else the copy or why it failed.
  private cross(
    values: Array<Value>,
    label: string,
    waiting: Array<PromiseObj>,
    back: Array<Function> | undefined,
  ):
    | { readonly ok: true; readonly args: ReadonlyArray<unknown> }
    | { readonly ok: false; readonly error: unknown }
    | Prefetch {
    const outer = reads.missing
    reads.missing = undefined
    reads.depth++
    try {
      const args = this.ctx.hosts!.toHost(values, label, waiting, back)
      return reads.missing !== undefined ? new Prefetch(reads.missing) : { ok: true, args }
    } catch (error) {
      return reads.missing !== undefined ? new Prefetch(reads.missing) : { ok: false, error }
    } finally {
      reads.depth--
      reads.missing = outer
    }
  }

  // Waits in the program for the promises, then calls `callee` again with the same arguments, which cross with their
  // values now, and the getter values read so far. A sync function's call waits where it is, as an `await` would; an
  // async one's settles `resolving`.
  private wait(
    promises: Array<PromiseObj>,
    callee: Value,
    values: Array<Value>,
    site: AstNode | undefined,
    resolving?: Resolving,
  ): HostResult {
    const builtins = this.ctx.builtins
    this.ctx.vm.pushInternal(
      internalCode("$vmHostWait"),
      [
        new Arr(builtins.Array, promises),
        callee,
        new Arr(builtins.Array, values),
        reads.list ?? new Arr(builtins.Array, []),
      ],
      site,
      resolving === undefined ? Mode.CALLER : Mode.ASYNC,
      resolving,
      resolving?.promise,
    )
    return ENTERED
  }

  // Runs an async call's program getters, then the call again (`$vmReplay`), in a frame that settles the call's promise.
  private read(prefetch: Prefetch, callee: Value, values: Array<Value>, site: AstNode | undefined): HostResult {
    const builtins = this.ctx.builtins
    const resolving = this.promises.resolving(this.promises.newPromise(), site)
    this.ctx.vm.pushInternal(
      internalCode("$vmReplay"),
      [
        callee,
        undefined,
        new Arr(builtins.Array, values),
        false,
        new Arr(builtins.Array, []),
        new Arr(builtins.Array, []),
        prefetch as unknown as Value,
      ],
      site,
      Mode.ASYNC,
      resolving,
      resolving.promise,
    )
    return ENTERED
  }

  /** The run id for `tag`: a concurrent session cell's own id, or this run's id. */
  runIdFor(tag: number | undefined): string {
    return tag === undefined ? this.runId : (this.cellRunIds.get(tag) ?? this.runId)
  }

  private nextKey(tag: number | undefined, id: number): string {
    if (tag === undefined) return `${this.runId}:${id}`
    const seq = this.cellNextIds.get(tag) ?? 0
    this.cellNextIds.set(tag, seq + 1)
    return `${this.runIdFor(tag)}:${seq}`
  }

  // What a host function left pending (a Promise, or an Effect): the program holds a promise for it.
  private pending(
    target: HostTarget,
    work: unknown,
    site: AstNode | undefined,
    id = this.nextID++,
    key?: string,
    tag = this.ctx.vm.activeTag,
  ): PromiseObj {
    const resolving = this.promises.resolving(this.promises.newPromise(), site)
    const call = new HostCall(id, key ?? this.nextKey(tag, id), target, "sync", [], false, resolving, site)
    call.tag = tag
    call.work = work
    this.queued.push(call)
    return resolving.promise
  }

  private queue(
    target: HostTarget,
    policy: HostPolicy,
    args: ReadonlyArray<unknown>,
    blocking: boolean,
    resolving: Resolving | undefined,
    site: AstNode | undefined,
  ): HostCall {
    const tag = this.ctx.vm.activeTag
    const id = this.nextID++
    const call = new HostCall(id, this.nextKey(tag, id), target, policy, args, blocking, resolving, site)
    call.tag = tag
    this.queued.push(call)
    return call
  }

  hasInboxFor(tag: number): boolean {
    return this.inbox.some((entry) => entry.call.tag === tag)
  }

  deliverFor(tag: number): void {
    const kept: Array<Delivery> = []
    const mine: Array<Delivery> = []
    for (const entry of this.inbox) {
      if (entry.call.tag === tag) mine.push(entry)
      else kept.push(entry)
    }
    this.inbox.length = 0
    for (const entry of kept) this.inbox.push(entry)
    for (const entry of mine) this.deliverOne(entry)
  }

  cancelTag(tag: number, makeError: () => Value): void {
    const keptQueued: Array<HostCall> = []
    for (const call of this.queued) {
      if (call.tag === tag) call.resolving?.reject(makeError())
      else keptQueued.push(call)
    }
    this.queued = keptQueued
    for (const [id, call] of [...this.running]) {
      if (call.tag !== tag) continue
      this.running.delete(id)
      call.resolving?.reject(makeError())
    }
    if (this.inbox.length > 0) {
      const kept = this.inbox.filter((entry) => entry.call.tag !== tag)
      this.inbox.length = 0
      for (const entry of kept) this.inbox.push(entry)
    }
    if (this.blocked?.tag === tag) this.blocked = undefined
    if (this.input?.call.tag === tag) this.input = undefined
    this.cellRunIds.delete(tag)
    this.cellNextIds.delete(tag)
  }

  /** Continues the job stopped at a blocking call with its outcome. */
  resume(input: { readonly call: HostCall; readonly completion: Completion }): HostResult {
    const call = input.call
    const completion = input.completion
    const hosts = this.ctx.hosts!
    if (!completion.ok) throw locate(hosts.failure(completion.error, call.label), call.site)
    if (hosts.isPending(completion.value)) return this.pending(call, completion.value, call.site)
    const value = hosts.fromHost(completion.value, call.label, call.owner)
    return call.policy === "sync-thenable" ? promiseLike(this.ctx, value) : value
  }

  /** Hands the queued calls to the driver: they are running from now on. */
  handOver(): Array<HostCall> {
    const calls = this.queued
    this.queued = []
    for (const call of calls) this.running.set(call.id, call)
    return calls
  }

  complete(id: number, completion: Completion): void {
    const call = this.running.get(id)
    if (call === undefined) return
    this.running.delete(id)
    // Its outcome is all that is left: the host function, its arguments, and what it returned are dropped.
    call.data = undefined
    call.fn = undefined
    call.work = undefined
    call.args = []
    if (call.blocking) {
      call.status = "completed"
      if (this.blocked !== call) return
      this.blocked = undefined
      this.input = { call, completion }
      return
    }
    this.inbox.push({ call, completion })
  }

  /** Settles the oldest completed concurrent call's promise; false when the inbox is empty. */
  deliver(): boolean {
    const delivery = this.inbox.shift()
    if (delivery === undefined) return false
    this.deliverOne(delivery)
    return true
  }

  private deliverOne(delivery: Delivery): void {
    const call = delivery.call
    const completion = delivery.completion
    call.status = "completed"
    this.ctx.vm.setActiveTag(call.tag)
    const resolving = call.resolving!
    const hosts = this.ctx.hosts!
    if (!completion.ok) {
      const failure = locate(hosts.failure(completion.error, call.label), call.site)
      traceFailure(failure, (node) => this.ctx.vm.stackTrace(node, resolving.promise))
      resolving.reject(failure)
      return
    }
    let value: Value
    try {
      value = hosts.fromHost(completion.value, call.label, call.owner)
    } catch (error) {
      resolving.reject(error)
      return
    }
    resolving.resolve(value)
  }
}

// Whether a call of `fn` is safe to run twice, decided once when the call is queued. A predicate gets the arguments as
// they crossed to the host; a throwing predicate, or one that gives something other than `true`, is not idempotent.
const idempotentCall = (fn: Fn<unknown>, args: ReadonlyArray<unknown>): boolean => {
  if (typeof fn.idempotent !== "function") return fn.idempotent === true
  try {
    return fn.idempotent(args) === true
  } catch {
    return false
  }
}
