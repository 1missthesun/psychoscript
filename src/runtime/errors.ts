import {
  type AstNode,
  type Diagnostic,
  HostFailure,
  PendingThrow,
  Throw,
  ToStringTagSymbol,
  sourceLocation,
  typeError,
} from "./model.js"
import { containsRuntimeReference, describeValue } from "./references.js"
import { createErrorValue, type ErrorType, isErrorType } from "./intrinsics.js"
import { constructor, methods, prototypeFrom, receiver, requiresNew } from "./native.js"
import {
  type Callable,
  define,
  defineAccessor,
  get,
  has,
  hasPrototype,
  hidden,
  type Native,
  Arr,
  ErrorObj,
  errorToString,
  Obj,
  coerceToString,
  peek,
  readonly,
  StackSlot,
  type Value,
} from "./objects.js"
import type { Interpreter } from "./interpreter.js"
import { Invoke } from "./signals.js"
import { withPrimitives, withReads } from "./callback.js"
import { formatValue } from "../stdlib/console.js"
import { inPrelude } from "./source.js"

/**
 * A host error's message as text. A host can store anything there; an object must not cross as itself, and turning it
 * into text would run its own methods.
 */
export const errorMessage = (error: Error): string => {
  const message: unknown = error.message
  if (typeof message === "string") return message
  if (message === undefined || typeof message === "function" || (typeof message === "object" && message !== null)) {
    return ""
  }
  return String(message)
}

/** A host error's name as a program error type, read once so a getter cannot pass the check and then change. */
export const errorType = (error: Error): ErrorType => {
  const name: unknown = error.name
  return typeof name === "string" && isErrorType(name) ? name : "Error"
}

/**
 * A failure as plain data. Its message is what Node prints for an uncaught error: `name: message` and the program's
 * stack where it was thrown, or for a value that is not an Error, `Uncaught <value>` and the stack of the throw.
 * `location` is the stack's innermost frame.
 */
export const normalizeError = (error: unknown): Diagnostic => {
  if (error instanceof PendingThrow) {
    return traced(error.kind, `${error.type}: ${error.message}`, error, error.suggestions)
  }

  if (error instanceof HostFailure) {
    const message = errorMessage(error)
    const header = message === "" ? errorType(error) : `${errorType(error)}: ${message}`
    return traced(error.kind, header, error, error.suggestions)
  }

  if (error instanceof Throw) {
    const value = error.value
    if (value instanceof ErrorObj) {
      if (value.failure) return normalizeError(value.failure)
      const stack = peek(value, "stack")
      const text = typeof stack === "string" && stack !== "" ? stack : errorToString(value)
      // A `stack` the program replaced with text naming no frame still says where the error was thrown.
      const frame = /^ {4}at (?:.* \()?<program>:(\d+):(\d+)\)?$/m.exec(text)
      if (frame === null) return traced("ExecutionFailure", text, error)
      const line = Number(frame[1])
      const column = Number(frame[2])
      // Text the program wrote may name a line no source has.
      const located = Number.isSafeInteger(line) && line >= 1 && Number.isSafeInteger(column) && column >= 1
      return { kind: "ExecutionFailure", message: text, ...(located ? { location: { line, column } } : {}) }
    }
    let message: string
    if (containsRuntimeReference(value)) {
      // Never expose runtime reference internals through thrown values.
      message = "a non-data value"
    } else if (typeof value === "string") {
      message = value
    } else {
      message = formatValue(value)
    }
    return traced("ExecutionFailure", `Uncaught ${message}`, error)
  }

  if (isHostStackOverflow(error)) {
    return {
      kind: "ExecutionFailure",
      message: "Execution exceeded the maximum nesting depth.",
    }
  }

  if (error instanceof Error) {
    return {
      kind: error.name === "SyntaxError" ? "ParseError" : "ExecutionFailure",
      message: errorMessage(error),
    }
  }

  return {
    kind: "ExecutionFailure",
    message: String(error),
  }
}

/** A diagnostic whose message is `header` and the failure's stack, located at the stack's innermost frame. */
const traced = (
  kind: string,
  header: string,
  failure: { readonly node?: AstNode; readonly trace?: string },
  suggestions?: ReadonlyArray<string>,
): Diagnostic => {
  const node = failure.node?.loc && !inPrelude(failure.node) ? failure.node : undefined
  return {
    kind,
    message: header + (failure.trace ?? (node ? stackFrame(node) : "")),
    ...(node ? { location: sourceLocation(node) } : {}),
    ...(suggestions && suggestions.length > 0 ? { suggestions } : {}),
  }
}

/**
 * Gives a located failure the program's stack at its location, from `trace`, the first time the run sees it thrown.
 * An Error with no stack lines, such as one a host function threw, gets them as its `stack`.
 */
export const traceFailure = (error: unknown, trace: (node: AstNode) => string): void => {
  if (!(error instanceof Throw || error instanceof PendingThrow || error instanceof HostFailure)) return
  const node = error.node
  if (!node?.loc || inPrelude(node)) return
  if (error instanceof Throw && error.value instanceof ErrorObj) {
    const slot = error.value.props.get("stack")
    if (slot instanceof StackSlot && slot.trace === "") slot.locate(trace(node))
    return
  }
  error.trace ??= trace(node)
}

/**
 * Gives a failure the source location of the expression that raised it, keeping the first one attached. Host errors
 * that escape a built-in become the equivalent program error here. A host failure is copied before it is located, as
 * the host may raise the same one again.
 */
export const locate = (error: unknown, node?: AstNode): unknown => {
  if (error instanceof PendingThrow) {
    if ((error.node === undefined || inPrelude(error.node)) && node) error.node = node
    return error
  }
  if (error instanceof Throw) {
    if (error.node === undefined && node) error.node = node
    return error
  }
  if (error instanceof HostFailure) {
    if (error.node !== undefined || !node) return error
    const located = new HostFailure(error.kind, error.message, error.suggestions)
    located.node = node
    return located
  }
  if (error instanceof Error) {
    return new PendingThrow(errorType(error), errorMessage(error), node)
  }
  return error
}

/**
 * The program value a handler receives for a failure; one failure always yields the same value. A host failure the run
 * never located has no stack of its own, so its `stack` names `site`, where the handler observed it, when there is one.
 */
export const materialize = <R>(ctx: Interpreter<R>, thrown: unknown, site?: AstNode): Value => {
  if (thrown instanceof Throw) return thrown.value
  const builtins = ctx.builtins
  if (thrown instanceof PendingThrow) {
    if (thrown.value === undefined) {
      const node = thrown.node
      thrown.value = createErrorValue(
        builtins[thrown.type],
        thrown.message,
        thrown.trace ?? (node?.loc && !inPrelude(node) ? stackFrame(node) : ""),
      )
      thrown.value.failure = thrown
    }
    return thrown.value
  }
  if (thrown instanceof HostFailure) {
    return createErrorValue(
      builtins[errorType(thrown)],
      errorMessage(thrown),
      thrown.trace ?? (site?.loc ? stackFrame(site) : ""),
    )
  }
  return createErrorValue(
    builtins[thrown instanceof Error ? errorType(thrown) : "Error"],
    normalizeError(thrown).message,
    site?.loc ? stackFrame(site) : "",
  )
}

/**
 * One V8-style `stack` line for a program site: `at name (<program>:line:col)`, or `at <program>:line:col` at top
 * level, with `async` after `at` for a frame awaiting the one above it. The location is in the submitted source and
 * never names a host file.
 */
export const stackFrame = (node: AstNode, name?: string, async = false): string => {
  const location = sourceLocation(node)
  const at = `<program>:${location.line}:${location.column}`
  // A function's name is the program's to set: one line, short, so it cannot make lines of its own.
  const label = name?.slice(0, 200).replace(/[\r\n\u2028\u2029]/g, " ")
  return `\n    at ${async ? "async " : ""}${label === undefined ? at : `${label} (${at})`}`
}

export const createAggregateErrorValue = <R>(
  ctx: Interpreter<R>,
  errors: Array<Value>,
  message: string,
  proto: Obj = ctx.builtins.AggregateError,
) => {
  const value = createErrorValue(proto, message)
  define(value, "errors", new Arr(ctx.builtins.Array, errors), { ...hidden })
  return value
}

// ES2022 `new Error(message, { cause })`: installed only when the options object has the property at all.
const withCause = (created: ErrorObj, options: Value) => {
  if (options instanceof Obj && has(options, "cause")) define(created, "cause", get(options, "cause"), hidden)
  return created
}

/** An error constructor such as `Error` or `TypeError`; callable with or without `new`, like JS. */
export const errorGlobal = <R>(type: ErrorType, ctx: Interpreter<R>) => {
  const builtins = ctx.builtins
  const prototype = builtins[type]
  const construct = (args: Array<Value>, newTarget: Callable) => {
    const proto = prototypeFrom(newTarget, prototype)
    if (type === "AggregateError") {
      const message = args[1]
      return withPrimitives(
        "string",
        message === undefined ? [] : [message],
        ([text]) => {
          return withReads(() => {
            const created = withCause(
              createErrorValue(proto, message === undefined ? undefined : coerceToString(text), ctx.vm.stackTrace()),
              args[2],
            )
            return new Invoke(ctx.prelude.fn("aggregateError"), undefined, [created, args[0]], undefined)
          })
        },
        true,
      )
    }
    const message = args[0]
    return withPrimitives(
      "string",
      message === undefined ? [] : [message],
      ([text]) =>
        withReads(() =>
          withCause(
            createErrorValue(proto, message === undefined ? undefined : coerceToString(text), ctx.vm.stackTrace()),
            args[1],
          ),
        ),
      true,
    )
  }
  const ctor: Native = constructor(builtins, prototype, {
    name: type,
    length: type === "AggregateError" ? 2 : 1,
    call: (_, args) => construct(args, ctor),
    construct,
  })
  if (type === "Error") {
    methods(builtins, prototype, [
      [
        "toString",
        0,
        (thisValue) => withReads(() => errorToString(receiver(Obj, thisValue, "Error.prototype.toString"), get)),
      ],
    ])
    methods(builtins, ctor, [["isError", 1, (_, args) => args[0] instanceof ErrorObj]])
    return ctor
  }
  // Derived constructors extend Error itself, so its statics are inherited. The globals table creates Error first.
  ctor.proto = get(builtins.Error, "constructor") as Obj
  return ctor
}

const domExceptionCodes: Readonly<Record<string, readonly [code: number, constant: string]>> = {
  IndexSizeError: [1, "INDEX_SIZE_ERR"],
  DOMStringSizeError: [2, "DOMSTRING_SIZE_ERR"],
  HierarchyRequestError: [3, "HIERARCHY_REQUEST_ERR"],
  WrongDocumentError: [4, "WRONG_DOCUMENT_ERR"],
  InvalidCharacterError: [5, "INVALID_CHARACTER_ERR"],
  NoDataAllowedError: [6, "NO_DATA_ALLOWED_ERR"],
  NoModificationAllowedError: [7, "NO_MODIFICATION_ALLOWED_ERR"],
  NotFoundError: [8, "NOT_FOUND_ERR"],
  NotSupportedError: [9, "NOT_SUPPORTED_ERR"],
  InUseAttributeError: [10, "INUSE_ATTRIBUTE_ERR"],
  InvalidStateError: [11, "INVALID_STATE_ERR"],
  SyntaxError: [12, "SYNTAX_ERR"],
  InvalidModificationError: [13, "INVALID_MODIFICATION_ERR"],
  NamespaceError: [14, "NAMESPACE_ERR"],
  InvalidAccessError: [15, "INVALID_ACCESS_ERR"],
  ValidationError: [16, "VALIDATION_ERR"],
  TypeMismatchError: [17, "TYPE_MISMATCH_ERR"],
  SecurityError: [18, "SECURITY_ERR"],
  NetworkError: [19, "NETWORK_ERR"],
  AbortError: [20, "ABORT_ERR"],
  URLMismatchError: [21, "URL_MISMATCH_ERR"],
  QuotaExceededError: [22, "QUOTA_EXCEEDED_ERR"],
  TimeoutError: [23, "TIMEOUT_ERR"],
  InvalidNodeTypeError: [24, "INVALID_NODE_TYPE_ERR"],
  DataCloneError: [25, "DATA_CLONE_ERR"],
}

/** A `DOMException` error object (`instanceof DOMException` and `instanceof Error`). */
export const createDomException = <R>(
  ctx: Interpreter<R>,
  message: string,
  name: string,
  trace = ctx.vm.stackTrace(),
  proto: Obj = ctx.builtins.DOMException,
): ErrorObj => {
  const value = createErrorValue(proto, message, trace)
  define(value, "name", name, hidden)
  return value
}

export const createAbortError = <R>(ctx: Interpreter<R>): ErrorObj =>
  createDomException(ctx, "The operation was aborted.", "AbortError")

export const createTimeoutError = <R>(ctx: Interpreter<R>): ErrorObj =>
  createDomException(ctx, "The operation timed out.", "TimeoutError", "")

const constantAttrs = { writable: false, enumerable: true, configurable: false } as const

/** The WebIDL `DOMException(message = "", name = "Error")` constructor; inherits from `Error`. */
export const domExceptionGlobal = <R>(ctx: Interpreter<R>) => {
  const builtins = ctx.builtins
  const prototype = builtins.DOMException
  const ctor = constructor(builtins, prototype, {
    name: "DOMException",
    length: 0,
    call: requiresNew("DOMException"),
    construct: (args, newTarget) => {
      const proto = prototypeFrom(newTarget, prototype)
      const rawMessage = args[0] === undefined ? "" : args[0]
      const rawName = args[1] === undefined ? "Error" : args[1]
      return withPrimitives(
        ["string", "string"],
        [rawMessage, rawName],
        ([message, name]) => createDomException(ctx, coerceToString(message), coerceToString(name), ctx.vm.stackTrace(), proto),
        true,
      )
    },
  })
  ctor.proto = get(builtins.Error, "constructor") as Obj
  defineAccessor(prototype, "code", (thisValue) => {
    if (!(thisValue instanceof ErrorObj) || !hasPrototype(thisValue, prototype)) {
      throw typeError(`get DOMException.prototype.code called on incompatible receiver ${describeValue(thisValue)}.`)
    }
    const name = peek(thisValue, "name")
    return typeof name === "string" && Object.hasOwn(domExceptionCodes, name) ? domExceptionCodes[name]![0] : 0
  })
  define(prototype, ToStringTagSymbol, "DOMException", readonly)
  for (const [code, constant] of Object.values(domExceptionCodes)) {
    define(ctor, constant, code, constantAttrs)
    define(prototype, constant, code, constantAttrs)
  }
  return ctor
}

/** Whether the host ran out of stack: a RangeError in V8 and JavaScriptCore, an InternalError in SpiderMonkey. */
export const isHostStackOverflow = (error: unknown): error is Error =>
  (error instanceof RangeError || (error instanceof Error && error.name === "InternalError")) &&
  /call stack|recursion/i.test(error.message)
