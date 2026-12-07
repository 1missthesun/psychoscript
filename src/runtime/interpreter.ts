import type { HostBridge } from "../snapshot/codec.js"
import { Vm } from "../vm.js"
import { globals } from "./globals.js"
import type { Builtins } from "./intrinsics.js"
import { IntrinsicNames } from "./intrinsic-names.js"
import { type AstNode, type Binding, IteratorSymbol, PendingThrow } from "./model.js"
import { isRuntimeModule, moduleName, resolveModule } from "./modules.js"
import { define, type HostNamespace, keys, peek, makingIntrinsics, nativeRule, Obj, Protector, type Value } from "./objects.js"
import type { HostResult } from "../host.js"
import { Prelude } from "../prelude/prelude.js"
import type { ConsoleState } from "../stdlib/console.js"
import type { NodeId, Source } from "./source.js"

/** What a host namespace does, by the global it is under; see `HostNamespace`. */
export type NamespaceHandler = {
  /** The names directly under `path`, for `Object.keys` and `for...in`. */
  readonly keys: (path: ReadonlyArray<string>) => ReadonlyArray<string>
  /** Calls the function at `path`. */
  readonly call: (path: ReadonlyArray<string>, args: Array<Value>, site: AstNode | undefined) => HostResult
}

/**
 * One program execution: the VM that runs it, captured logs, and the global scope built once.
 *
 * Its state is in two parts. The built-ins (`builtins`, the prelude, the protector and every intrinsic object) are made
 * once; a run that leaves them as made (`clean`) hands them to the next run of the same Runtime (see `reset` and
 * `attach`). Everything else belongs to one run and is made again for each: the VM, the logs, the global scope, the
 * host globals and what the program loaded. A new field must take a side (see `test/reuse.test.ts`).
 */
export class Interpreter<R> {
  readonly builtins: Builtins
  logs!: Array<string>
  /** Runs program code, and keeps the job queue, promises, and host calls the program waits on. */
  vm!: Vm
  /** Names for this runtime's intrinsics, taken before any program code can change a built-in. */
  intrinsics!: IntrinsicNames
  /** The built-ins written in psychoscript, and the scope they close over. */
  readonly prelude: Prelude
  /** How the program meets its host globals: calls, values crossing, and saving what they return; see `hostGlobals`. */
  hosts: HostBridge | undefined
  /** The host namespaces among the globals, by the global they are under. */
  hostNamespaces!: Map<string, NamespaceHandler>
  /** The parsed sources this execution runs, by id, so a `NodeId` resolves to its node. */
  sources!: Map<string, Source>
  /** The global bindings: the intrinsics, the host's globals, and the program's bindings. */
  globalScope!: Map<string, Binding>
  /** @internal */
  modules!: Map<string, Value>
  private moduleGlobals!: Readonly<Record<string, string>>
  /** @internal */
  namespaces!: Map<string, Obj>
  /** Whether arrays may still be iterated directly; see `Protector`. Saved with the run. */
  readonly protector = new Protector()
  /** What `console.count`, `group` and `time` remember between calls. Saved with the run. */
  consoleState!: ConsoleState
  /** Every object made with the intrinsics, by id. */
  private readonly made: ReadonlyArray<Obj>
  /** The intrinsic globals, by name, as made. */
  private readonly intrinsicGlobals: ReadonlyArray<readonly [string, Value]>
  /** Their bindings, made once: every run's global scope starts as a copy. */
  private readonly intrinsicScope: ReadonlyMap<string, Binding>

  constructor(options: {
    readonly builtins: Builtins
    readonly logs?: Array<string>
    /** Module names that load a global, beyond its own name; see `Runtime.Options`. */
    readonly modules?: Readonly<Record<string, string>> | undefined
    /** The host's globals (extensions, a test harness): made again, the same way, when a saved run is restored. */
    readonly globals?: (ctx: Interpreter<R>) => ReadonlyArray<readonly [string, Value]>
    /** Data bound for this program, part of its saved state; host globals of the same name win. */
    readonly bindings?: (ctx: Interpreter<R>) => ReadonlyArray<readonly [string, Value]>
  }) {
    this.builtins = options.builtins
    // Everything made from here to the host globals is an intrinsic, with a static id (see `IntrinsicNames`).
    const [[intrinsics, prelude], made] = makingIntrinsics(Object.values(this.builtins), this.builtins.Function, () => {
      const intrinsics = globals(this)
      return [intrinsics, new Prelude(this as Interpreter<unknown>, intrinsics)] as const
    })
    this.prelude = prelude
    this.made = made
    this.intrinsicGlobals = intrinsics
    this.intrinsicScope = new Map<string, Binding>([
      // Program code has no receiver: top-level `this` is undefined, as in a module.
      ["this", { value: undefined }],
      ...intrinsics.map(([name, value]) => [name, { value }] as const),
    ])
    this.builtins.Array.guard = { key: IteratorSymbol, protector: this.protector }
    this.builtins.Iterator.guard = { key: "next", protector: this.protector }
    this.reset()
    this.attach(options)
    nativeRule.sealed.add(this.builtins.Function)
  }

  /**
   * Whether every built-in is still as made: no intrinsic changed (see `changed`) and the protector is intact. Only
   * then may the next run use them.
   */
  get clean(): boolean {
    if (!this.protector.intact) return false
    const made = this.made
    for (let i = 0; i < made.length; i++) if (made[i]!.intrinsic <= 0) return false
    return true
  }

  /**
   * Drops everything of the run it served and keeps only the built-ins: a new VM, logs, global scope, console state and
   * module caches, and no host globals. Called on a clean runtime only, before `attach` binds it to another run.
   */
  reset(): void {
    this.logs = []
    this.hosts = undefined
    this.hostNamespaces = new Map()
    this.sources = new Map()
    this.modules = new Map()
    this.moduleGlobals = {}
    this.namespaces = new Map()
    this.consoleState = { counts: new Map(), timers: new Map(), indent: "" }
    this.globalScope = new Map(this.intrinsicScope)
    this.intrinsics = this.names([])
    // The VM never runs host work itself, so it does not need the services that work runs with.
    this.vm = new Vm(this as Interpreter<unknown>)
  }

  /** Binds the runtime, fresh or `reset`, to a run: its logs, module names, host globals and bindings. */
  attach(options: {
    readonly logs?: Array<string>
    readonly modules?: Readonly<Record<string, string>> | undefined
    readonly globals?: (ctx: Interpreter<R>) => ReadonlyArray<readonly [string, Value]>
    readonly bindings?: (ctx: Interpreter<R>) => ReadonlyArray<readonly [string, Value]>
  }): void {
    if (options.logs !== undefined) this.logs = options.logs
    this.moduleGlobals = options.modules ?? {}
    const hosts = options.globals?.(this) ?? []
    if (hosts.length > 0) this.intrinsics = this.names(hosts)
    for (const [name, value] of [...(options.bindings?.(this) ?? []), ...hosts]) {
      this.globalScope.set(name, { value })
    }
  }

  private names(hosts: ReadonlyArray<readonly [string, Value]>): IntrinsicNames {
    return new IntrinsicNames(
      this.made,
      {
        globals: this.intrinsicGlobals,
        builtins: this.builtins,
        internals: [
          ["Prelude", this.prelude.functions],
          ["PreludeHelpers", this.prelude.helpers],
        ],
      },
      hosts,
    )
  }

  /** A module, as `require` returns it and a default import binds it: a global, by its Node module name. */
  module(specifier: string, site?: AstNode): Value {
    const name = moduleName(specifier)
    const cached = this.modules.get(name)
    if (cached !== undefined) return cached
    const module = resolveModule(name, (global) => this.globalScope.get(global)?.value, this.moduleGlobals)
    if (module === undefined) throw new PendingThrow("Error", cannotImport(specifier), site)
    this.modules.set(name, module)
    return module
  }

  /**
   * What `import * as` and `import()` see: the module's own properties, and the module itself as `default`, the way
   * Node presents a CommonJS module.
   */
  namespace(specifier: string, site?: AstNode): Obj {
    const module = this.module(specifier, site)
    const name = moduleName(specifier)
    const cached = this.namespaces.get(name)
    if (cached) return cached
    const namespace = new Obj(null)
    // Data only: making a namespace runs no program getter.
    if (module instanceof Obj) for (const key of keys(module)) define(namespace, key, peek(module, key))
    define(namespace, "default", module)
    this.namespaces.set(name, namespace)
    return namespace
  }

  /** The names directly under a namespace path. */
  namespaceKeys(value: HostNamespace): ReadonlyArray<string> {
    return this.namespaceHandler(value).keys(value.path)
  }

  /** Calls the function a namespace path names. */
  callNamespace(value: HostNamespace, args: Array<Value>, site: AstNode | undefined): HostResult {
    return this.namespaceHandler(value).call(value.path, args, site)
  }

  private namespaceHandler(value: HostNamespace): NamespaceHandler {
    const handler = this.hostNamespaces.get(value.root)
    if (handler === undefined) throw new PendingThrow("TypeError", `The namespace ${value.root} is not available.`)
    return handler
  }

  /** The node a `NodeId` names, in one of this execution's sources. */
  node(id: NodeId): AstNode | undefined {
    return this.sources.get(id.source)?.node(id)
  }
}

/** Why `specifier` can't be loaded, split so the error names the kind of import that failed. */
function cannotImport(specifier: string): string {
  if (specifier.startsWith(".") || specifier.startsWith("/") || specifier.startsWith("file:"))
    return `Cannot import "${specifier}": local files can't be imported.`
  if (isRuntimeModule(specifier)) return `Cannot import "${specifier}": this runtime doesn't provide it.`
  return `Cannot import "${specifier}": packages can't be installed here.`
}
