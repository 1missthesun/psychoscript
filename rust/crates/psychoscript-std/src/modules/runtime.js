// The module runtime: "std:modules".
//
// It is a cached boot module: the runtime compiles and runs it once, and the VM state it leaves behind is cloned
// into every run. What it returns installs the global "__ps_mod", which is what lowered imports and exports call.
//
// The caches below are top-level consts, so a BootImage clones them fresh into every run and a snapshot of a run
// carries them: a module is one object per run, resolved once. Nothing here touches a host global at the top level:
// "__ps_mod_host" and the built-in "require" are read inside the functions that use them, so the boot image holds
// no per-run host handle. The intrinsics the JSON path needs are snapshotted here for the same reason.

const jsonParse = JSON.parse
const defineProperty = Object.defineProperty
const objectKeys = Object.keys
const objectSeal = Object.seal

// The namespaces of modules and host values, by module id or "@host:" + specifier.
const nsCache = Object.create(null)
// Cached synchronous evaluation failures, by module id (so a failed sync module throws once and caches the error).
const errorCache = Object.create(null)
// The namespaces of JSON modules, by module id.
const jsonNsCache = Object.create(null)
// Cached JSON evaluation failures, by module id (so a bad JSON module throws once and caches the error).
const jsonErrorCache = Object.create(null)
// The promises of async (top-level await) modules, by module id.
const promiseCache = Object.create(null)
// What an async module waits for while it evaluates: waiting[referrer] is the ids it is currently awaiting.
const waiting = Object.create(null)

const hasOwn = (object, name) => Object.prototype.hasOwnProperty.call(object, name)

function makeNamespace() {
  const ns = Object.create(null)
  Object.defineProperty(ns, Symbol.toStringTag, { value: "Module" })
  return ns
}

// Makes "name" a non-configurable live binding of a property of "source" on "target".
function bind(target, name, source) {
  Object.defineProperty(target, name, {
    enumerable: true,
    configurable: false,
    get: () => source[name],
  })
}

// A host or runtime module reached through the built-in "require", as a sealed ES namespace.
function fallback(spec) {
  const key = "@host:" + spec
  if (hasOwn(nsCache, key)) return nsCache[key]
  const v = require(spec)
  const ns = makeNamespace()
  if (v !== null && (typeof v === "object" || typeof v === "function")) {
    for (const k of Object.keys(v)) bind(ns, k, v)
  }
  if (!hasOwn(ns, "default")) {
    Object.defineProperty(ns, "default", {
      enumerable: true,
      configurable: false,
      get: () => v,
    })
  }
  Object.seal(ns)
  nsCache[key] = ns
  return ns
}

// A module the host holds as a plain value (a global, a std:* part), as a sealed ES namespace.
function valueNs(id) {
  if (hasOwn(nsCache, id)) return nsCache[id]
  const v = __ps_mod_host.value(id)
  const ns = makeNamespace()
  if (v !== null && (typeof v === "object" || typeof v === "function")) {
    for (const k of Object.keys(v)) bind(ns, k, v)
  }
  if (!hasOwn(ns, "default")) {
    Object.defineProperty(ns, "default", {
      enumerable: true,
      configurable: false,
      get: () => v,
    })
  }
  Object.seal(ns)
  nsCache[id] = ns
  return ns
}

// Forwards unambiguous non-default exports from one or more "export * from" sources onto "target" as live
// bindings. Keys already defined on "target" (explicit exports) take precedence; keys exported by two or more
// distinct star sources are ambiguous and excluded per ECMA-262.
function reexportAll(target, sources) {
  const seen = Object.create(null)
  for (const source of sources) {
    for (const k of Object.keys(source)) {
      if (k === "default" || hasOwn(target, k)) continue
      if (hasOwn(seen, k)) {
        if (seen[k] !== source) seen[k] = null
      } else {
        seen[k] = source
      }
    }
  }
  for (const k of Object.keys(seen)) {
    const source = seen[k]
    if (source === null) continue
    Object.defineProperty(target, k, {
      enumerable: true,
      configurable: false,
      get: () => source[k],
    })
  }
}

// Single-source convenience wrapper kept for backwards compatibility with precompiled modules.
function reexport(target, source) {
  reexportAll(target, [source])
}

// Whether "fromId" is still waiting on "targetId", directly or through what it imported: the cycle test for
// top-level await, so A -> B -> A breaks instead of deadlocking.
function isWaitingOn(fromId, targetId) {
  const visited = Object.create(null)
  const stack = [fromId]
  while (stack.length > 0) {
    const cur = stack.pop()
    if (cur === targetId) return true
    if (visited[cur]) continue
    visited[cur] = true
    const deps = waiting[cur]
    if (deps !== undefined) {
      for (const next of deps) stack.push(next)
    }
  }
  return false
}

function addWait(referrer, id) {
  if (referrer === undefined || referrer === null || referrer === "") return
  let deps = waiting[referrer]
  if (deps === undefined) {
    deps = waiting[referrer] = []
  }
  if (deps.indexOf(id) < 0) deps.push(id)
}

function clearWait(referrer, id) {
  const deps = waiting[referrer]
  if (deps === undefined) return
  const at = deps.indexOf(id)
  if (at >= 0) deps.splice(at, 1)
  if (deps.length === 0) delete waiting[referrer]
}

// A JSON module's namespace once its factory has parsed it, or its cached failure.
function evalJson(id) {
  if (hasOwn(jsonErrorCache, id)) throw jsonErrorCache[id].err
  if (hasOwn(jsonNsCache, id)) return jsonNsCache[id]
  const ns = makeNamespace()
  try {
    const factory = __ps_mod_host.eval(id, "json")
    factory(ns, jsonParse, defineProperty)
    objectSeal(ns)
    jsonNsCache[id] = ns
    return ns
  } catch (e) {
    jsonErrorCache[id] = { err: e }
    throw e
  }
}

// A synchronous import: the module's namespace once its factory has run.
function sync(referrer, spec, kind) {
  const isJson = kind === "json"
  const info = isJson
    ? __ps_mod_host.lookup(referrer, spec, "json")
    : __ps_mod_host.lookup(referrer, spec)
  if (info.k === 3) throw new SyntaxError(info.err)
  if (isJson) {
    if (info.k !== 1) throw new Error('Cannot import "' + spec + '" as JSON.')
    return evalJson(info.id)
  }
  if (info.k === 0) return fallback(spec)
  if (info.k === 2) return valueNs(info.id)
  if (info.tla) {
    throw new Error(
      'Cannot synchronously import async module "' + spec + '" (uses top-level await) from "' + referrer + '"',
    )
  }
  if (hasOwn(errorCache, info.id)) throw errorCache[info.id].err
  if (hasOwn(nsCache, info.id)) return nsCache[info.id]
  const ns = makeNamespace()
  // Register before running the factory, so a synchronous cycle sees the namespace at once.
  nsCache[info.id] = ns
  try {
    const factory = __ps_mod_host.eval(info.id)
    factory(ns, __ps_mod, info.id)
    Object.seal(ns)
    return ns
  } catch (e) {
    delete nsCache[info.id]
    errorCache[info.id] = { err: e }
    throw e
  }
}

// An import that may await a module: always a promise, and never a synchronous throw.
// "allowCycleShortcut" is true for lowered static TLA imports and false for dynamic import().
function loadAsync(referrer, spec, allowCycleShortcut, kind) {
  const shortcut = allowCycleShortcut !== false
  const isJson = kind === "json"
  let info
  try {
    info = isJson
      ? __ps_mod_host.lookup(referrer, spec, "json")
      : __ps_mod_host.lookup(referrer, spec)
  } catch (e) {
    return Promise.reject(e)
  }
  if (info.k === 3) return Promise.reject(new SyntaxError(info.err))
  if (isJson) {
    if (info.k !== 1) return Promise.reject(new Error('Cannot import "' + spec + '" as JSON.'))
    try {
      return Promise.resolve(evalJson(info.id))
    } catch (e) {
      return Promise.reject(e)
    }
  }
  if (info.k === 0) {
    try {
      return Promise.resolve(fallback(spec))
    } catch (e) {
      return Promise.reject(e)
    }
  }
  if (info.k === 2) {
    try {
      return Promise.resolve(valueNs(info.id))
    } catch (e) {
      return Promise.reject(e)
    }
  }
  if (!info.tla) {
    if (hasOwn(errorCache, info.id)) return Promise.reject(errorCache[info.id].err)
    if (hasOwn(nsCache, info.id)) return Promise.resolve(nsCache[info.id])
    try {
      const ns = makeNamespace()
      nsCache[info.id] = ns
      const factory = __ps_mod_host.eval(info.id)
      factory(ns, __ps_mod, info.id)
      Object.seal(ns)
      return Promise.resolve(ns)
    } catch (e) {
      delete nsCache[info.id]
      errorCache[info.id] = { err: e }
      return Promise.reject(e)
    }
  }
  if (hasOwn(promiseCache, info.id)) {
    // A cycle back into a module already evaluating breaks instead of deadlocking.
    if (shortcut && referrer && isWaitingOn(info.id, referrer)) {
      return Promise.resolve(nsCache[info.id])
    }
    const existing = promiseCache[info.id]
    // Record wait edge even on cache hits so later cycle edges (A awaits X, B hits promiseCache[A], A imports B)
    // are visible to isWaitingOn and cannot deadlock!
    if (shortcut && referrer) {
      addWait(referrer, info.id)
      existing.then(
        () => clearWait(referrer, info.id),
        () => clearWait(referrer, info.id),
      )
    }
    return existing
  }
  // The namespace of a module whose factory has started but whose promise isn't published yet.
  if (hasOwn(nsCache, info.id)) {
    if (shortcut) return Promise.resolve(nsCache[info.id])
    // Dynamic import() during a TLA module's synchronous prefix waits for its evaluation promise.
    return Promise.resolve().then(() =>
      hasOwn(promiseCache, info.id) ? promiseCache[info.id] : nsCache[info.id],
    )
  }
  const ns = makeNamespace()
  nsCache[info.id] = ns
  addWait(referrer, info.id)
  let factory
  try {
    factory = __ps_mod_host.eval(info.id)
  } catch (e) {
    clearWait(referrer, info.id)
    delete nsCache[info.id]
    return Promise.reject(e)
  }
  let p
  try {
    // An async factory defines its exports in its synchronous prefix, before it returns its promise, so the
    // namespace is complete for anyone who reaches it during that prefix.
    p = Promise.resolve(factory(ns, __ps_mod, info.id)).then(() => {
      Object.seal(ns)
      return ns
    })
  } catch (e) {
    clearWait(referrer, info.id)
    delete nsCache[info.id]
    return Promise.reject(e)
  }
  // Publish before returning: concurrent importers of a diamond share this exact promise.
  promiseCache[info.id] = p
  p.then(
    () => {
      clearWait(referrer, info.id)
    },
    () => {
      clearWait(referrer, info.id)
      delete nsCache[info.id]
    },
  )
  return p
}

// import(): performs ECMA-262 ToString and import attribute validation inside the promise boundary (rejecting a
// Symbol, throwing toString, and rejecting bad options), and waits for the full module evaluation promise.
function dyn(referrer, spec, options) {
  try {
    if (typeof spec === "symbol") {
      throw new TypeError("Cannot convert a Symbol value to a string")
    }
    const text = `${spec}`
    let kind = "js"
    if (options !== undefined) {
      if ((typeof options !== "object" || options === null) && typeof options !== "function") {
        throw new TypeError("Import options must be an object.")
      }
      const withObj = options.with
      if (withObj !== undefined) {
        if ((typeof withObj !== "object" || withObj === null) && typeof withObj !== "function") {
          throw new TypeError("Import options 'with' must be an object.")
        }
        const keys = objectKeys(withObj)
        let badKey = null
        let badType = null
        for (let i = 0; i < keys.length; i++) {
          const k = keys[i]
          const v = withObj[k]
          if (typeof v !== "string") {
            throw new TypeError("Import attribute '" + k + "' must be a string.")
          }
          if (k !== "type") {
            if (badKey === null && badType === null) badKey = k
          } else if (v !== "json") {
            if (badKey === null && badType === null) badType = v
          } else {
            kind = "json"
          }
        }
        if (badKey !== null) {
          throw new TypeError("Unsupported import attribute '" + badKey + "' on '" + text + "'.")
        }
        if (badType !== null) {
          throw new TypeError("Unsupported import attribute 'type: " + badType + "' on '" + text + "'.")
        }
      }
    }
    return loadAsync(referrer, text, false, kind)
  } catch (e) {
    return Promise.reject(e)
  }
}

const __ps_mod = { fallback, valueNs, reexport, reexportAll, sync, async: loadAsync, dyn }

return { __ps_mod }
