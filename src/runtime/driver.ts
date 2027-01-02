import type { Json } from "../data.js"
import {
  DurableFn,
  type Fn,
  HostDefect,
  HostWork,
  Interrupted,
  type ObservedCall,
  type ObservedSlot,
  promiseControllers,
  type Reported,
  type Settled,
} from "./contract.js"
import type { UnloadedCell } from "../opcodes.js"
import { SnapshotError } from "../snapshot/snapshot.js"
import type { HostCall } from "../scheduler.js"
import { locate } from "./errors.js"
import { type AstNode, HostFailure, PendingThrow } from "./model.js"
import type { Vm } from "../vm.js"
import { abrupt, type Completion, Interruption, normal } from "./signals.js"

/** What `Driver.run` returns once the run was suspended: its state is saved, and the VM stopped. */
export const SUSPENDED: unique symbol = Symbol("psychoscript.suspended")

/** What `Driver.run` returns once `cancel` stopped it (a timeout, or the caller interrupting the run). */
export const CANCELLED: unique symbol = Symbol("psychoscript.cancelled")

/**
 * Lets the host's event loop run before the next slice: `setImmediate` where there is one (Node, Bun), else a
 * `MessageChannel` message (browsers, where `setTimeout(0)` waits at least 4 ms once nested), else `setTimeout`, else a
 * microtask on timerless hosts.
 */
export const yieldToHost = (): Promise<void> =>
  new Promise((resolve) => {
    if (typeof setImmediate === "function") return void setImmediate(resolve)
    if (typeof MessageChannel === "function") {
      // A port listening keeps some runtimes alive, so each yield closes its own channel.
      const channel = new MessageChannel()
      channel.port1.onmessage = () => {
        channel.port1.close()
        resolve()
      }
      channel.port2.postMessage(undefined)
      return
    }
    if (typeof setTimeout === "function") {
      try {
        setTimeout(resolve, 0)
        return
      } catch {}
    }
    void Promise.resolve().then(resolve)
  })

// How long a run of loads the store answers at once may keep the event loop from running (as `Vm`'s slice).
const FAULT_SLICE_MS = 1
// Maximum signed 32-bit delay accepted by `setTimeout` before runtimes overflow it to 1 ms.
const MAX_TIMER_DELAY = 0x7fff_ffff

// A group that is still unloaded right after loading it: the session's bindings and the closures holding the group
// disagree, and loading it again would change nothing.
export const stillUnloaded = (unloaded: UnloadedCell) =>
  new SnapshotError(
    `Loading the session binding${unloaded.names.length === 1 ? "" : "s"} ${unloaded.names.map((name) => `'${name}'`).join(", ")} from the store left ${unloaded.names.length === 1 ? "it" : "them"} unloaded, so the cell can't continue.`,
  )

/** For tests: `onPark` is called each time a run has nothing to do but wait on host calls in flight. */
export const parking: { onPark?: () => void } = {}

/** Optional per-cell hooks used when one `Driver` multiplexes concurrent session cells. */
export type DriverHooks = {
  readonly contextFor?: (tag: number | undefined) => unknown
  /** Restores the active cell's run state after a synchronous host-call entry initiated via `contextFor`. */
  readonly restoreContext?: () => void
  readonly canLaunch?: (tag: number | undefined) => boolean
  /** Handles a completed tagged cell; return `true` to keep the driver loop running. */
  readonly onCellDone?: (tag: number, completion: Completion) => boolean
  /** Handles a `SnapshotError` or `Interrupted` from faulting an unloaded island; return `true` to keep running. */
  readonly onCellFaultError?: (tag: number | undefined, error: SnapshotError | Interrupted) => boolean
  /** Handles an interrupted blocking host call belonging to `tag`; return `true` to keep the driver running. */
  readonly onCellInterrupted?: (tag: number) => boolean
  /** Handles a `stuck` stop; return `"wait"` to park or `"stop"` to end the loop. */
  readonly onStuck?: (node: AstNode | undefined) => "wait" | "stop"
}

/**
 * Runs the VM (see `Vm`): the only place program execution meets the host. It calls `vm.run` until the program ends,
 * and does what each stop asks: yields to the event loop for a slice, and starts the host calls the VM queued,
 * reporting each outcome back with `vm.complete`. Calls in flight live only here, by host call id, and never become
 * part of the VM's state.
 *
 * A durable call runs as two parts, `start` then `wait`, so suspending can detach the second and keep the JSON data
 * `start` gave. An idempotent call in flight is detached and aborted on suspend, and the call is saved as queued to run
 * again on resume. The VM can be swapped for a restored one between stops (the round-trip test mode does); an outcome
 * goes to whichever VM is current, by host call id.
 */
export class Driver {
  private readonly pending = new Map<number, Pending>()
  // Durable calls whose `wait` reported its end to an observer's `after`, by call id; `cancel` reports nothing
  // then. Kept here, not in a wrapper, so a rebuilt function sees it too (see `Host.observe` and `Reported`).
  private readonly reported = new Set<number>()
  // The object each durable call's observer saw in `start`, by call id, so its `wait` or `cancel` gives `after` the
  // same one; kept here for the same reason (see `Host.observe` and `ObservedSlot`).
  private readonly observed = new Map<number, ObservedCall>()
  // Calls stopped to suspend or end the run: their outcomes are not reported.
  private readonly detached = new Set<number>()
  private wake: (() => void) | undefined
  private timer: ReturnType<typeof setTimeout> | undefined
  private timerAt = Infinity
  private stopping = false
  private stopped: Promise<void> | undefined
  private suspending = false
  private cancelled = false
  // Blocking host work interrupted on its own, which interrupts the execution.
  private interrupted = false
  private done = false
  /** Called at every slice and host stop, before queued calls start: the round-trip test mode swaps the VM. */
  checkpoint: (() => void) | undefined

  constructor(
    public vm: Vm,
    /** The run's opaque context, given to every host call. */
    private readonly context: unknown,
    private readonly drainJobs = false,
    private readonly onFault?: (unloaded: UnloadedCell) => void | Promise<void>,
    private readonly hooks?: DriverHooks,
  ) {}

  private contextOf(tag: number | undefined): unknown {
    return this.hooks?.contextFor !== undefined ? this.hooks.contextFor(tag) : this.context
  }

  /** Wakes a parked driver loop (for example when a new concurrent session cell is queued). */
  poke(): void {
    this.wake?.()
  }

  private armTimer(): void {
    const next = this.vm.nextTimerDeadline()
    if (next === undefined) {
      this.clearTimer()
      return
    }
    if (this.timer !== undefined && this.timerAt === next) return
    this.clearTimer()
    if (typeof setTimeout !== "function") return
    this.timerAt = next
    const delay = Math.min(Math.max(0, next - Date.now()), MAX_TIMER_DELAY)
    try {
      this.timer = setTimeout(() => {
        this.timer = undefined
        this.timerAt = Infinity
        this.poke()
      }, delay)
    } catch {
      this.timerAt = Infinity
    }
  }

  private clearTimer(): void {
    if (this.timer === undefined) return
    const handle = this.timer
    this.timer = undefined
    this.timerAt = Infinity
    if (typeof clearTimeout === "function") {
      try {
        clearTimeout(handle)
      } catch {}
    }
  }

  private fireTimers(): void {
    if (!this.suspending && !this.cancelled && !this.interrupted) this.vm.fireTimers(Date.now())
  }

  /**
   * Runs the VM until the program's body completes, then returns how it ended, `SUSPENDED` once the run was suspended
   * (see `detach`), or `CANCELLED` once cancelled. Host work it started may still be running; `interrupt` stops it.
   * Host work interrupted on its own that reaches the program's body, or blocking host work that is interrupted,
   * rejects with `Interrupted`.
   */
  async run(): Promise<Completion | typeof SUSPENDED | typeof CANCELLED> {
    // The group the last fault loaded, until a stop that isn't a fault: a load that left it unloaded faults again at
    // once, and loading it again would never end.
    let loaded: UnloadedCell | undefined
    let yielded = performance.now()
    try {
      while (true) {
        if (this.interrupted) throw new Interrupted()
        if (this.suspending) return SUSPENDED
        if (this.cancelled) return CANCELLED
        const stop = this.vm.run(this.drainJobs)
        if (stop.kind !== "fault") loaded = undefined
        switch (stop.kind) {
          case "fault": {
            this.checkpoint?.()
            if (this.interrupted || this.suspending || this.cancelled) continue
            if (this.onFault === undefined) {
              return abrupt(new PendingThrow("Error", "Unloaded session binding cannot be read without a store."))
            }
            const unloaded = stop.unloaded
            try {
              if (loaded !== undefined && loaded.key === unloaded.key) throw stillUnloaded(unloaded)
              loaded = unloaded
              const loading = this.onFault(unloaded)
              if (loading instanceof Promise) {
                await new Promise<void>((resolve, reject) => {
                  this.wake = () => {
                    if (this.interrupted || this.suspending || this.cancelled) resolve()
                  }
                  loading.then(resolve, reject)
                }).finally(() => {
                  this.wake = undefined
                })
                if (this.interrupted || this.suspending || this.cancelled) continue
              }
            } catch (error) {
              loaded = undefined
              if (
                (error instanceof SnapshotError || error instanceof Interrupted) &&
                this.hooks?.onCellFaultError?.(this.vm.activeTag, error)
              ) {
                continue
              }
              if (error instanceof Interrupted || error instanceof SnapshotError) throw error
              if (this.interrupted || this.suspending || this.cancelled) continue
              this.vm.unwind(new PendingThrow("Error", error instanceof Error ? error.message : String(error)))
            }
            // Loads a store answers at once, or with a promise that settles in microtasks (an `async` wrapper over a
            // synchronous database), never reach the event loop, so timeouts and aborts couldn't fire: yield once a slice's
            // worth of time has gone by since the last real yield.
            if (performance.now() - yielded >= FAULT_SLICE_MS) {
              await yieldToHost()
              yielded = performance.now()
              this.fireTimers()
            }
            continue
          }
          case "slice":
            this.checkpoint?.()
            await yieldToHost()
            yielded = performance.now()
            this.fireTimers()
            continue
          case "host":
            if (stop.calls.length === 0) {
              this.armTimer()
              parking.onPark?.()
              await this.settled()
              this.fireTimers()
              continue
            }
            this.checkpoint?.()
            // Suspended now: the calls stay queued, and start on resume.
            if (this.suspending) continue
            for (const handed of stop.calls) this.launch(this.vm.call(handed.id) ?? handed)
            continue
          case "stuck": {
            if (this.hooks?.onStuck !== undefined) {
              const action = this.hooks.onStuck(stop.node)
              if (action === "wait") {
                await this.settled()
                continue
              }
              return CANCELLED
            }
            return abrupt(
              new PendingThrow(
                "Error",
                "The program is waiting on a promise that can never settle: nothing else is running, so nothing can resolve it. There are no timers or sleep, so don't wait or poll inside a program.",
                stop.node,
              ),
            )
          }
          case "done": {
            if (stop.tag !== undefined && this.hooks?.onCellDone !== undefined) {
              if (this.hooks.onCellDone(stop.tag, stop.completion)) continue
              return CANCELLED
            }
            const outcome = stop.completion
            if (!outcome.ok && outcome.error instanceof Interruption) throw new Interrupted()
            return outcome
          }
          default: {
            const unhandled: never = stop
            throw new Error(`Unhandled VM stop: ${JSON.stringify(unhandled)}`)
          }
        }
      }
    } finally {
      this.clearTimer()
      this.done = true
    }
  }

  /** Whether `run` has exited (flipped synchronously before its returned promise settles). */
  get finished(): boolean {
    return this.done
  }

  /**
   * Whether the run holds live host values: a call whose function can't be found again, that waits on its result, or
   * whose arguments hold host functions.
   */
  get holdsHostValues(): boolean {
    return this.vm.calls().some((call) => call.work !== undefined || call.path === undefined || call.holdsFunctions)
  }

  /** Whether no host call is in flight or waiting to start. */
  get idle(): boolean {
    return this.pending.size === 0 && this.vm.calls().length === 0
  }

  /**
   * Stops the run to suspend it, once its state is saved: `run` returns `SUSPENDED` at its next step, and calls in
   * flight are detached, so ending them reports nothing.
   */
  detach(): void {
    this.suspending = true
    this.clearTimer()
    for (const id of this.pending.keys()) this.detached.add(id)
    this.wake?.()
  }

  /** Stops the run: `run` returns `CANCELLED` at its next step. */
  cancel(): void {
    this.cancelled = true
    this.clearTimer()
    this.wake?.()
  }

  /**
   * Stops host work still running, aborting each call and waiting for host work that can be waited on; a durable
   * call's work is cancelled unless the run was suspended.
   */
  interrupt(): Promise<void> {
    this.stopping = true
    return (this.stopped ??= this.stopCalls(undefined))
  }

  /** Stops only host work belonging to concurrent session cell `tag`. */
  interruptTag(tag: number): Promise<void> {
    return this.stopCalls(tag)
  }

  private async stopCalls(tag: number | undefined): Promise<void> {
    while (true) {
      const entries: Array<Pending> = []
      for (const [id, entry] of [...this.pending]) {
        if (tag !== undefined && entry.tag !== tag) continue
        this.pending.delete(id)
        if (tag !== undefined) this.detached.add(id)
        entries.push(entry)
      }
      if (entries.length === 0) break
      for (const entry of entries) entry.abort()
      await Promise.all(entries.map((entry) => entry.done))
    }
    // A suspended run's durable work keeps running, to be waited on at resume.
    if (this.suspending) return
    const calls = tag === undefined ? this.vm.calls() : this.vm.calls().filter((call) => call.tag === tag)
    for (const call of calls) {
      if (call.status !== "started") continue
      call.status = "completed"
      const fn = this.function(call)
      if (!(fn instanceof DurableFn)) continue
      const entry = new Pending(call.tag)
      await new Promise<void>((resolve) => {
        const ctx = this.contextOf(call.tag)
        try {
          settle(fn.cancel(call.data as Json, this.call(call, entry, ctx)), entry, ctx, () => resolve())
        } catch {
          resolve()
        } finally {
          this.hooks?.restoreContext?.()
        }
      })
    }
    // `wait` or `cancel` has run by now, and its `after` with it.
    for (const call of calls) {
      if (tag !== undefined) this.detached.delete(call.id)
      this.ended(call.id)
    }
  }

  /** Starts queued calls (and waits on durable `started` calls), optionally filtered to cell `tag`. */
  resume(tag?: number): void {
    if (this.suspending) return
    if (tag === undefined) this.fireTimers()
    for (const call of this.vm.calls()) {
      if (tag !== undefined && call.tag !== tag) continue
      if (call.status === "queued") this.launch(call)
      else if (call.status === "started") this.wait(call)
    }
    if (tag !== undefined) this.poke()
  }

  // Starts host work now; its outcome goes back to the VM: a blocking call's continues the job that made it, a
  // concurrent call's waits in the inbox and settles its promise in a later job, in completion order.
  private launch(call: HostCall): void {
    if (this.hooks?.canLaunch !== undefined && !this.hooks.canLaunch(call.tag)) return
    call.status = "running"
    const work = call.work
    if (work !== undefined) return this.begin(call, () => work)
    const fn = this.function(call)
    if (fn === undefined) {
      return this.begin(call, () => {
        throw new HostFailure("ExecutionFailure", `${call.label} is not available in this runtime.`)
      })
    }
    if (fn instanceof DurableFn) {
      return this.begin(
        call,
        (context) => fn.start(call.args, context),
        (data) => {
          const current = this.vm.call(call.id)
          if (current === undefined) return this.ended(call.id)
          current.status = "started"
          current.data = data as Json
          if (this.stopping || this.detached.has(call.id)) return
          this.wait(current)
        },
      )
    }
    this.begin(call, (context) => fn.run(call.args, context))
  }

  private wait(call: HostCall): void {
    const fn = this.function(call)
    if (fn === undefined) {
      return this.begin(call, () => {
        throw new HostFailure("ExecutionFailure", `${call.label} is not available in this runtime.`)
      })
    }
    if (!(fn instanceof DurableFn)) {
      return this.begin(call, () => {
        throw new HostFailure("ExecutionFailure", `${call.label} is no longer a durable function in this runtime.`)
      })
    }
    this.begin(call, (context) => fn.wait(call.data as Json, context))
  }

  // The call's host function: the one it was made with, or, in a restored run, the one at its path now.
  private function(call: HostCall): Fn<unknown> | DurableFn<unknown> | undefined {
    if (call.fn !== undefined) return call.fn
    if (call.path === undefined) return undefined
    return (call.fn = this.vm.ctx.hosts?.resolve(call.path, this.vm.hosts.runIdFor(call.tag)))
  }

  private call(call: HostCall, entry: Pending, context: unknown): CallContext {
    const reported: Reported = {
      get: () => this.reported.has(call.id),
      set: () => void this.reported.add(call.id),
    }
    const observed: ObservedSlot = {
      get: () => this.observed.get(call.id),
      set: (value) => void this.observed.set(call.id, value),
    }
    return new CallContext(call.key, call.args, () => this.suspending, entry, context, reported, observed)
  }

  // A call is over: its observer state is not needed again, and `after` has run by now.
  private ended(id: number): void {
    this.observed.delete(id)
    this.reported.delete(id)
  }

  // Runs `make` now, so host functions run before the VM runs another job, and settles what it gives. A success goes
  // to `next` when given, otherwise to the VM.
  private begin(
    call: HostCall,
    make: (context: CallContext) => unknown,
    next?: (value: unknown) => void,
  ): void {
    const id = call.id
    const entry = new Pending(call.tag)
    this.pending.set(id, entry)
    const finish = (settled: Settled) => {
      if (this.pending.get(id) === entry) this.pending.delete(id)
      this.report(id, settled, next)
    }
    const ctx = this.contextOf(call.tag)
    try {
      let result: unknown
      try {
        result = make(this.call(call, entry, ctx))
      } catch (error) {
        return finish({ ok: false, error })
      }
      settle(result, entry, ctx, finish)
    } finally {
      this.hooks?.restoreContext?.()
    }
  }

  private report(id: number, settled: Settled, next: ((value: unknown) => void) | undefined): void {
    if (next !== undefined && settled.ok) return next(settled.value)
    // Stopped to end or suspend the run: nothing is left to settle. `stop` drops the observer state once `cancel`
    // has run; a suspend keeps it, because the call was detached, not ended.
    if (this.stopping || this.detached.has(id)) return
    const call = this.vm.call(id)
    if (call === undefined) return this.ended(id)
    const interrupted = !settled.ok && settled.error instanceof Interrupted
    if (call.blocking && interrupted) {
      if (call.tag !== undefined && this.hooks?.onCellInterrupted?.(call.tag)) {
        this.ended(id)
        this.wake?.()
        return
      }
      // Blocking work interrupted on its own interrupts the execution.
      this.interrupted = true
      this.wake?.()
      return
    }
    this.vm.complete(
      id,
      settled.ok
        ? normal(settled.value)
        : abrupt(
            interrupted
              ? new Interruption()
              : settled.error instanceof HostDefect
                ? locate(settled.error.error, call.site)
                : settled.error,
          ),
    )
    this.wake?.()
    this.ended(id)
  }

  private settled(): Promise<void> {
    if (this.vm.ready || this.suspending || this.cancelled || this.interrupted) return Promise.resolve()
    return new Promise((resolve) => {
      this.wake = () => {
        this.wake = undefined
        resolve()
      }
    })
  }
}

// What a host call gets (see `Call`); its signal is made only when read.
class CallContext {
  constructor(
    readonly key: string,
    readonly args: ReadonlyArray<unknown>,
    readonly suspending: () => boolean,
    private readonly entry: Pending,
    readonly context: unknown,
    readonly reported: Reported,
    readonly observed: ObservedSlot,
  ) {}
  get signal(): AbortSignal {
    return this.entry.signal
  }
}

// One call in flight: its abort controller, made when the call first reads its signal, and, for `HostWork`, how to
// stop it and when it ends, which stopping the run waits for.
class Pending {
  constructor(readonly tag?: number) {}
  controller: AbortController | undefined
  // The controller of a call the VM made itself, whose Promise this entry settles.
  made: (() => AbortController | undefined) | undefined
  stop: (() => void) | void = undefined
  done: Promise<void> | undefined
  get signal(): AbortSignal {
    return (this.controller ??= new AbortController()).signal
  }
  abort(): void {
    this.controller?.abort()
    this.made?.()?.abort()
    this.stop?.()
  }
}

// Settles what a host function returned: `HostWork` starts, a Promise settles, and anything else is its value.
const settle = (result: unknown, entry: Pending, context: unknown, finish: (settled: Settled) => void): void => {
  if (result instanceof HostWork) {
    entry.made = promiseControllers.get(result)
    let ended = false
    let resolve: (() => void) | undefined
    entry.stop = result.start(context, (settled) => {
      ended = true
      resolve?.()
      finish(settled)
    })
    if (!ended) entry.done = new Promise<void>((done) => (resolve = done))
    return
  }
  if (result instanceof Promise) {
    entry.made = promiseControllers.get(result)
    result.then(
      (value) => finish({ ok: true, value }),
      (error) => finish({ ok: false, error }),
    )
    return
  }
  finish({ ok: true, value: result })
}
