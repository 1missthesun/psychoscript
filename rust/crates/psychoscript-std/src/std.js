// The JavaScript half of psychoscript-std: the web's shapes over the host functions of "__std".
//
// It follows the WinterTC Minimum Common API where a part has a web standard (fetch, Request, Response, Blob, File,
// FormData, the streams, AbortController, CompressionStream, crypto), and keeps the parts that have none (env, fs,
// process, time, zip) as small as they can be. URL, URLSearchParams, Headers, TextEncoder, TextDecoder, atob, btoa and
// structuredClone are psychoscript's own.
//
// This file is the cached boot module "std:library": the runtime compiles it once and runs it once, and the VM state
// it leaves behind is cloned into every run, installing what it returns as globals. A host global is read lazily,
// inside the function that uses it, and never here at the top: the boot image outlives any one run.

const has = (part) => (typeof __std_parts !== "undefined" ? __std_parts : __std.parts).includes(part)

function hide(object, name, value) {
  Object.defineProperty(object, name, { value, writable: true, enumerable: false, configurable: false })
}

// ---- errors ------------------------------------------------------------------------------------------------------

class DOMException extends Error {
  constructor(message = "", name = "Error") {
    super(message)
    this.name = name
  }
}

// A failure of a host function, as the web's error for it. The host says which with "kind".
function fix(error) {
  if (error === null || typeof error !== "object" || typeof error.kind !== "string") return error
  const made = error.kind === "TypeError" ? new TypeError(error.message)
    : error.kind === "Error" ? new Error(error.message)
    : new DOMException(error.message, error.kind)
  if (error.code !== undefined) made.code = error.code
  return made
}

function call(fn, ...args) {
  try {
    return fn(...args)
  } catch (error) {
    throw fix(error)
  }
}

async function wait(fn, ...args) {
  try {
    return await fn(...args)
  } catch (error) {
    throw fix(error)
  }
}

// Options as the host reads them: an object's own enumerable data properties. One of "names" that is inherited, not
// enumerable or a getter would read as not there, so it is an error instead.
function own(options, names, what) {
  if (options === null || typeof options !== "object") return options
  for (const name of names) {
    if (!(name in options)) continue
    const found = Object.getOwnPropertyDescriptor(options, name)
    if (found === undefined || !found.enumerable || !("value" in found)) {
      throw new TypeError(`${what}'s ${name} is an own, enumerable property of its options, not inherited or a getter`)
    }
  }
  return options
}

// ---- bytes -------------------------------------------------------------------------------------------------------

const encoder = new TextEncoder()
const decoder = new TextDecoder()

// A BufferSource as a Uint8Array over the same bytes.
function view(source) {
  if (source instanceof Uint8Array) return source
  if (source instanceof ArrayBuffer) return new Uint8Array(source)
  if (ArrayBuffer.isView(source)) return new Uint8Array(source.buffer, source.byteOffset, source.byteLength)
  return undefined
}

// A chunk of a body as bytes: text is UTF-8.
function chunkBytes(chunk) {
  if (typeof chunk === "string") return encoder.encode(chunk)
  const bytes = view(chunk)
  if (bytes === undefined) throw new TypeError("a body's chunks are strings, ArrayBuffers or views of one")
  return bytes
}

function concat(chunks) {
  let length = 0
  for (const chunk of chunks) length += chunk.length
  const out = new Uint8Array(length)
  let at = 0
  for (const chunk of chunks) {
    out.set(chunk, at)
    at += chunk.length
  }
  return out
}

// A Uint8Array's bytes as an ArrayBuffer of exactly that length.
function buffer(bytes) {
  if (bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength) return bytes.buffer
  return bytes.slice().buffer
}

// ---- AbortController ---------------------------------------------------------------------------------------------

class AbortSignal {
  constructor() {
    this.aborted = false
    this.reason = undefined
    this.onabort = null
    hide(this, "_listeners", [])
  }
  addEventListener(type, listener) {
    if (type === "abort" && typeof listener === "function") this._listeners.push(listener)
  }
  removeEventListener(type, listener) {
    if (type !== "abort") return
    const at = this._listeners.indexOf(listener)
    if (at >= 0) this._listeners.splice(at, 1)
  }
  throwIfAborted() {
    if (this.aborted) throw this.reason
  }
  static abort(reason) {
    const signal = new AbortSignal()
    abortSignal(signal, reason)
    return signal
  }
  static timeout(ms) {
    const signal = new AbortSignal()
    __std.clock.sleep(ms).then(() => abortSignal(signal, new DOMException("The operation timed out.", "TimeoutError")))
    return signal
  }
  static any(signals) {
    const signal = new AbortSignal()
    for (const other of signals) {
      if (other.aborted) {
        abortSignal(signal, other.reason)
        return signal
      }
    }
    for (const other of signals) other.addEventListener("abort", () => abortSignal(signal, other.reason))
    return signal
  }
}

function abortSignal(signal, reason) {
  if (signal.aborted) return
  signal.aborted = true
  signal.reason = reason === undefined ? new DOMException("The operation was aborted.", "AbortError") : reason
  const event = { type: "abort", target: signal }
  if (typeof signal.onabort === "function") signal.onabort(event)
  for (const listener of [...signal._listeners]) listener(event)
}

class AbortController {
  constructor() {
    this.signal = new AbortSignal()
  }
  abort(reason) {
    abortSignal(this.signal, reason)
  }
}

// ---- streams -----------------------------------------------------------------------------------------------------
//
// The parts of the Streams standard a driver needs to move a body: a ReadableStream with a default reader, async
// iteration, pipeTo, pipeThrough and tee; a WritableStream with a default writer; a TransformStream. There are no
// byte streams and no BYOB readers, and a TransformStream's readable side doesn't push back on its writable side.

function streamPull(stream) {
  if (stream._pulling || stream._state !== "readable" || typeof stream._source.pull !== "function") return
  if (stream._queue.length >= stream._highWaterMark && stream._waiting.length === 0) return
  stream._pulling = true
  stream._started
    .then(() => stream._source.pull(stream._controller))
    .then(
      () => {
        stream._pulling = false
        if (stream._waiting.length > 0) streamPull(stream)
      },
      (error) => {
        stream._pulling = false
        streamError(stream, error)
      },
    )
}

function streamFinish(stream) {
  stream._state = "closed"
  for (const waiter of stream._waiting.splice(0)) waiter.resolve({ value: undefined, done: true })
  stream._closed.resolve(undefined)
}

function streamError(stream, error) {
  if (stream._state !== "readable") return
  stream._state = "errored"
  stream._error = error
  stream._queue.length = 0
  for (const waiter of stream._waiting.splice(0)) waiter.reject(error)
  stream._closed.reject(error)
}

function streamCancel(stream, reason) {
  stream._disturbed = true
  if (stream._state !== "readable") return Promise.resolve(undefined)
  stream._queue.length = 0
  streamFinish(stream)
  if (typeof stream._source.cancel !== "function") return Promise.resolve(undefined)
  try {
    return Promise.resolve(stream._source.cancel(reason)).then(() => undefined)
  } catch (error) {
    return Promise.reject(error)
  }
}

function streamRead(stream) {
  stream._disturbed = true
  if (stream._queue.length > 0) {
    const value = stream._queue.shift()
    if (stream._closing && stream._queue.length === 0) streamFinish(stream)
    else streamPull(stream)
    return Promise.resolve({ value, done: false })
  }
  if (stream._state === "closed") return Promise.resolve({ value: undefined, done: true })
  if (stream._state === "errored") return Promise.reject(stream._error)
  const read = new Promise((resolve, reject) => stream._waiting.push({ resolve, reject }))
  streamPull(stream)
  return read
}

function deferred() {
  const out = {}
  out.promise = new Promise((resolve, reject) => {
    out.resolve = resolve
    out.reject = reject
  })
  // A stream nobody watches the end of may still fail: that is not an unhandled rejection.
  out.promise.catch(() => undefined)
  return out
}

class ReadableStreamDefaultReader {
  constructor(stream) {
    if (stream._locked) throw new TypeError("The stream is locked to another reader.")
    stream._locked = true
    hide(this, "_stream", stream)
  }
  get closed() {
    return this._stream === null ? Promise.reject(new TypeError("The reader was released.")) : this._stream._closed.promise
  }
  read() {
    if (this._stream === null) return Promise.reject(new TypeError("The reader was released."))
    return streamRead(this._stream)
  }
  cancel(reason) {
    if (this._stream === null) return Promise.reject(new TypeError("The reader was released."))
    return streamCancel(this._stream, reason)
  }
  releaseLock() {
    if (this._stream === null) return
    this._stream._locked = false
    this._stream = null
  }
}

class ReadableStream {
  constructor(source = {}, strategy = {}) {
    hide(this, "_source", source)
    hide(this, "_queue", [])
    hide(this, "_waiting", [])
    hide(this, "_state", "readable")
    hide(this, "_error", undefined)
    hide(this, "_closing", false)
    hide(this, "_pulling", false)
    hide(this, "_locked", false)
    hide(this, "_disturbed", false)
    hide(this, "_closed", deferred())
    hide(this, "_highWaterMark", typeof strategy.highWaterMark === "number" ? strategy.highWaterMark : 1)
    const stream = this
    hide(this, "_controller", {
      get desiredSize() {
        return stream._highWaterMark - stream._queue.length
      },
      enqueue(chunk) {
        if (stream._state !== "readable" || stream._closing) throw new TypeError("The stream is closed.")
        const waiter = stream._waiting.shift()
        if (waiter !== undefined) waiter.resolve({ value: chunk, done: false })
        else stream._queue.push(chunk)
      },
      close() {
        if (stream._state !== "readable" || stream._closing) return
        stream._closing = true
        if (stream._queue.length === 0) streamFinish(stream)
      },
      error(error) {
        streamError(stream, error)
      },
    })
    let started
    try {
      started = typeof source.start === "function" ? source.start(this._controller) : undefined
    } catch (error) {
      started = Promise.reject(error)
    }
    hide(this, "_started", Promise.resolve(started))
    this._started.then(() => streamPull(stream), (error) => streamError(stream, error))
  }
  get locked() {
    return this._locked
  }
  getReader() {
    return new ReadableStreamDefaultReader(this)
  }
  cancel(reason) {
    if (this._locked) return Promise.reject(new TypeError("The stream is locked to a reader."))
    return streamCancel(this, reason)
  }
  async pipeTo(destination, options = {}) {
    if (this._locked) throw new TypeError("The stream is locked to another reader.")
    if (destination === null || typeof destination !== "object" || typeof destination.getWriter !== "function") {
      throw new TypeError("The destination is not a WritableStream.")
    }
    const writer = destination.getWriter()
    let reader
    try {
      reader = this.getReader()
    } catch (error) {
      writer.releaseLock()
      throw error
    }
    try {
      for (;;) {
        const { value, done } = await reader.read()
        if (done) break
        await writer.write(value)
      }
      if (options.preventClose !== true) await writer.close()
    } catch (error) {
      if (options.preventCancel !== true) await reader.cancel(error).catch(() => undefined)
      if (options.preventAbort !== true) await writer.abort(error).catch(() => undefined)
      throw error
    } finally {
      reader.releaseLock()
      writer.releaseLock()
    }
  }
  pipeThrough(transform, options) {
    if (this._locked) throw new TypeError("The stream is locked to another reader.")
    if (transform === null || typeof transform !== "object") {
      throw new TypeError("A transform has a readable and a writable stream.")
    }
    const { writable, readable } = transform
    if (
      writable === null
      || typeof writable !== "object"
      || typeof writable.getWriter !== "function"
      || readable === null
      || typeof readable !== "object"
    ) {
      throw new TypeError("A transform has a readable and a writable stream.")
    }
    if (writable.locked) throw new TypeError("The stream is locked to another writer.")
    this.pipeTo(writable, options).catch(() => undefined)
    return readable
  }
  tee() {
    const reader = this.getReader()
    const branches = [
      { controller: null, cancelled: false, reason: undefined },
      { controller: null, cancelled: false, reason: undefined },
    ]
    let reading = null
    let closed = false
    const fail = (error) => {
      closed = true
      for (const branch of branches) {
        if (!branch.cancelled) branch.controller.error(error)
      }
    }
    const pump = () => {
      if (reading !== null) return reading
      if (closed || (branches[0].cancelled && branches[1].cancelled)) return undefined
      reading = reader.read().then(
        ({ value, done }) => {
          reading = null
          if (closed) return
          if (done) {
            closed = true
            for (const branch of branches) {
              if (!branch.cancelled) branch.controller.close()
            }
            return
          }
          for (const branch of branches) {
            if (!branch.cancelled) branch.controller.enqueue(value)
          }
        },
        (error) => {
          reading = null
          fail(error)
        },
      )
      return reading
    }
    // The first branch's cancel resolves right away so sequential "await a.cancel(); await b.text()" cannot deadlock.
    const make = (branch) => new ReadableStream({
      start: (controller) => { branch.controller = controller },
      pull: pump,
      cancel: (reason) => {
        branch.cancelled = true
        branch.reason = reason
        if (branches[0].cancelled && branches[1].cancelled && !closed) {
          closed = true
          return reader.cancel([branches[0].reason, branches[1].reason])
        }
        return undefined
      },
    })
    const pair = [make(branches[0]), make(branches[1])]
    reader.closed.catch(fail)
    return pair
  }
  values() {
    const reader = this.getReader()
    return {
      next() {
        return reader.read().then((result) => {
          if (result.done) reader.releaseLock()
          return result
        })
      },
      async return(value) {
        await reader.cancel(value)
        reader.releaseLock()
        return { value, done: true }
      },
      [Symbol.asyncIterator]() {
        return this
      },
    }
  }
  [Symbol.asyncIterator]() {
    return this.values()
  }
  static from(iterable) {
    if (iterable instanceof ReadableStream) return iterable
    const iterator = typeof iterable[Symbol.asyncIterator] === "function"
      ? iterable[Symbol.asyncIterator]()
      : iterable[Symbol.iterator]()
    return new ReadableStream({
      async pull(controller) {
        const { value, done } = await iterator.next()
        if (done) controller.close()
        else controller.enqueue(value)
      },
      async cancel(reason) {
        if (typeof iterator.return === "function") await iterator.return(reason)
      },
    })
  }
}

class WritableStreamDefaultWriter {
  constructor(stream) {
    if (stream._locked) throw new TypeError("The stream is locked to another writer.")
    stream._locked = true
    hide(this, "_stream", stream)
  }
  get closed() {
    return this._stream._closed.promise
  }
  get ready() {
    return Promise.resolve(undefined)
  }
  get desiredSize() {
    return this._stream._state === "writable" ? 1 : 0
  }
  write(chunk) {
    const stream = this._stream
    if (stream._state !== "writable") return Promise.reject(stream._error ?? new TypeError("The stream is closed."))
    const written = stream._chain.then(() => {
      if (stream._state === "errored") throw stream._error
      return typeof stream._sink.write === "function" ? stream._sink.write(chunk, stream._controller) : undefined
    })
    stream._chain = written.then(() => undefined, (error) => writableError(stream, error))
    return written.then(() => undefined)
  }
  close() {
    const stream = this._stream
    if (stream._state !== "writable") return Promise.reject(stream._error ?? new TypeError("The stream is closed."))
    stream._state = "closing"
    const closed = stream._chain.then(() => {
      if (stream._state === "errored") throw stream._error
      return typeof stream._sink.close === "function" ? stream._sink.close() : undefined
    })
    return closed.then(
      () => {
        if (stream._state === "errored") throw stream._error
        stream._state = "closed"
        stream._closed.resolve(undefined)
      },
      (error) => {
        writableError(stream, error)
        throw error
      },
    )
  }
  abort(reason) {
    const stream = this._stream
    if (stream._state === "closed" || stream._state === "errored") return Promise.resolve(undefined)
    writableError(stream, reason)
    if (typeof stream._sink.abort !== "function") return Promise.resolve(undefined)
    try {
      return Promise.resolve(stream._sink.abort(reason)).then(() => undefined)
    } catch (error) {
      return Promise.reject(error)
    }
  }
  releaseLock() {
    this._stream._locked = false
  }
}

function writableError(stream, error) {
  if (stream._state === "closed" || stream._state === "errored") return
  stream._state = "errored"
  stream._error = error
  stream._closed.reject(error)
}

class WritableStream {
  constructor(sink = {}) {
    hide(this, "_sink", sink)
    hide(this, "_state", "writable")
    hide(this, "_error", undefined)
    hide(this, "_locked", false)
    hide(this, "_closed", deferred())
    const stream = this
    hide(this, "_controller", { error: (error) => writableError(stream, error) })
    let started
    try {
      started = typeof sink.start === "function" ? sink.start(this._controller) : undefined
    } catch (error) {
      started = Promise.reject(error)
    }
    hide(this, "_chain", Promise.resolve(started).then(() => undefined, (error) => writableError(stream, error)))
  }
  get locked() {
    return this._locked
  }
  getWriter() {
    return new WritableStreamDefaultWriter(this)
  }
  close() {
    const writer = this.getWriter()
    return writer.close().finally(() => writer.releaseLock())
  }
  abort(reason) {
    const writer = this.getWriter()
    return writer.abort(reason).finally(() => writer.releaseLock())
  }
}

class TransformStream {
  constructor(transformer = {}) {
    let readable
    let writable
    let phase = "active"
    let cancelling = null
    const fail = (error) => {
      phase = "done"
      readable.error(error)
      writable.error(error)
    }
    // Any callback failure must error both sides: once writable is errored, pipeTo's abort is a no-op.
    const run = (fn) => {
      try {
        return Promise.resolve(fn()).catch((error) => {
          fail(error)
          throw error
        })
      } catch (error) {
        fail(error)
        return Promise.reject(error)
      }
    }
    const cancelOnce = (reason, onSettled) => {
      if (phase === "cancelling") return cancelling.then(onSettled)
      if (phase !== "active") {
        onSettled()
        return undefined
      }
      if (typeof transformer.cancel !== "function") {
        phase = "done"
        onSettled()
        return undefined
      }
      phase = "cancelling"
      cancelling = run(() => transformer.cancel(reason)).then(() => {
        phase = "done"
        onSettled()
      })
      return cancelling
    }
    this.readable = new ReadableStream({
      start: (controller) => { readable = controller },
      // A transformed stream that is let go of must let go of what it holds: a compression handle, a request.
      cancel: (reason) =>
        cancelOnce(reason, () => {
          if (phase !== "flushing") writable.error(reason)
        }),
    })
    const controller = {
      get desiredSize() {
        return readable.desiredSize
      },
      enqueue: (chunk) => readable.enqueue(chunk),
      error: (error) => fail(error),
      terminate: () => {
        readable.close()
        // Calling terminate() inside flush() closes readable without making writer.close() reject.
        if (phase !== "flushing") {
          phase = "done"
          writable.error(new TypeError("The stream is closed."))
        }
      },
    }
    this.writable = new WritableStream({
      start: (sink) => {
        writable = sink
        if (typeof transformer.start === "function") return run(() => transformer.start(controller))
      },
      write: (chunk) => {
        if (phase === "cancelling") {
          return cancelling.then(() => {
            throw this.writable._error ?? new TypeError("The stream is closed.")
          })
        }
        if (phase !== "active") {
          return Promise.reject(this.writable._error ?? new TypeError("The stream is closed."))
        }
        return run(() =>
          typeof transformer.transform === "function"
            ? transformer.transform(chunk, controller)
            : controller.enqueue(chunk),
        )
      },
      close: async () => {
        if (phase === "cancelling") {
          await cancelling
          throw this.writable._error ?? new TypeError("The stream is closed.")
        }
        if (phase !== "active") return
        phase = "flushing"
        if (typeof transformer.flush === "function") await run(() => transformer.flush(controller))
        readable.close()
      },
      abort: (reason) => cancelOnce(reason, () => readable.error(reason)),
    })
  }
}

class TextEncoderStream extends TransformStream {
  constructor() {
    super({ transform: (chunk, controller) => controller.enqueue(encoder.encode(String(chunk))) })
    this.encoding = "utf-8"
  }
}

class TextDecoderStream extends TransformStream {
  constructor(label = "utf-8", options) {
    const streaming = new TextDecoder(label, options)
    super({
      transform: (chunk, controller) => {
        const text = streaming.decode(chunkBytes(chunk), { stream: true })
        if (text !== "") controller.enqueue(text)
      },
      flush: (controller) => {
        const text = streaming.decode()
        if (text !== "") controller.enqueue(text)
      },
    })
    this.encoding = streaming.encoding
  }
}

// ---- Blob, File, FormData -----------------------------------------------------------------------------------------
//
// The web's containers for bytes and for a form, in memory. A FormData body goes out as multipart/form-data, which
// is how an API takes a file together with its metadata. A string part may hold a secret handle: it is revealed as
// the request leaves the process, like any other body.

class Blob {
  constructor(parts = [], options = {}) {
    const chunks = []
    for (const part of parts) {
      if (part instanceof Blob) chunks.push(part._bytes)
      else if (typeof part === "string") chunks.push(encoder.encode(part))
      else {
        const bytes = view(part)
        chunks.push(bytes === undefined ? encoder.encode(String(part)) : bytes.slice())
      }
    }
    hide(this, "_bytes", concat(chunks))
    this.type = options.type === undefined ? "" : String(options.type).toLowerCase()
  }
  get size() {
    return this._bytes.length
  }
  async bytes() {
    return this._bytes.slice()
  }
  async arrayBuffer() {
    return this._bytes.slice().buffer
  }
  async text() {
    return decoder.decode(this._bytes)
  }
  slice(start = 0, end = this._bytes.length, type = "") {
    return new Blob([this._bytes.slice(start, end)], { type })
  }
  stream() {
    const bytes = this._bytes
    return new ReadableStream({
      start(controller) {
        controller.enqueue(bytes)
        controller.close()
      },
    })
  }
}

class File extends Blob {
  constructor(parts, name, options = {}) {
    super(parts, options)
    this.name = String(name)
    this.lastModified = options.lastModified === undefined ? Date.now() : Number(options.lastModified)
  }
}

// One entry of a form: a name with text, or with a File. A Blob that is not a File becomes one named "blob".
function formEntry(name, value, filename) {
  if (!(value instanceof Blob)) return [String(name), String(value)]
  if (value instanceof File && filename === undefined) return [String(name), value]
  const named = filename === undefined ? "blob" : String(filename)
  return [String(name), new File([value], named, { type: value.type, lastModified: value.lastModified })]
}

class FormData {
  constructor() {
    hide(this, "_entries", [])
  }
  append(name, value, filename) {
    this._entries.push(formEntry(name, value, filename))
  }
  set(name, value, filename) {
    const entry = formEntry(name, value, filename)
    const at = this._entries.findIndex((existing) => existing[0] === entry[0])
    if (at < 0) {
      this._entries.push(entry)
      return
    }
    this._entries[at] = entry
    for (let index = this._entries.length - 1; index > at; index--) {
      if (this._entries[index][0] === entry[0]) this._entries.splice(index, 1)
    }
  }
  get(name) {
    const found = this._entries.find((entry) => entry[0] === String(name))
    return found === undefined ? null : found[1]
  }
  getAll(name) {
    return this._entries.filter((entry) => entry[0] === String(name)).map((entry) => entry[1])
  }
  has(name) {
    return this._entries.some((entry) => entry[0] === String(name))
  }
  delete(name) {
    for (let index = this._entries.length - 1; index >= 0; index--) {
      if (this._entries[index][0] === String(name)) this._entries.splice(index, 1)
    }
  }
  forEach(callback, thisArg) {
    for (const [name, value] of [...this._entries]) callback.call(thisArg, value, name, this)
  }
  entries() {
    return this._entries.map((entry) => [entry[0], entry[1]])[Symbol.iterator]()
  }
  keys() {
    return this._entries.map((entry) => entry[0])[Symbol.iterator]()
  }
  values() {
    return this._entries.map((entry) => entry[1])[Symbol.iterator]()
  }
  [Symbol.iterator]() {
    return this.entries()
  }
}

// A name or a file name inside a multipart header, escaped as the HTML standard has it.
const formName = (text) => text.replaceAll("\n", "%0A").replaceAll("\r", "%0D").replaceAll("\"", "%22")

// A form as a multipart/form-data body, after the HTML standard's encoding algorithm.
function encodeForm(form) {
  let boundary = "----psychoscriptFormBoundary"
  for (let index = 0; index < 24; index++) boundary += Math.floor(Math.random() * 16).toString(16)
  const chunks = []
  for (const [name, value] of form._entries) {
    let head = "--" + boundary + "\r\nContent-Disposition: form-data; name=\"" + formName(name) + "\""
    if (typeof value === "string") {
      // Line breaks in a text value are CRLF on the wire.
      chunks.push(encoder.encode(head + "\r\n\r\n" + value.replace(/\r\n|\r|\n/g, "\r\n") + "\r\n"))
      continue
    }
    head += "; filename=\"" + formName(value.name) + "\"\r\nContent-Type: " + (value.type === "" ? "application/octet-stream" : value.type)
    chunks.push(encoder.encode(head + "\r\n\r\n"), value._bytes, encoder.encode("\r\n"))
  }
  chunks.push(encoder.encode("--" + boundary + "--\r\n"))
  return { bytes: concat(chunks), type: "multipart/form-data; boundary=" + boundary }
}

function indexOfBytes(bytes, needle, from) {
  outer: for (let at = from; at <= bytes.length - needle.length; at++) {
    for (let index = 0; index < needle.length; index++) {
      if (bytes[at + index] !== needle[index]) continue outer
    }
    return at
  }
  return -1
}

// A body as a form: application/x-www-form-urlencoded, or multipart/form-data with the boundary its content type
// names.
function decodeForm(bytes, contentType) {
  const type = String(contentType ?? "")
  const essence = type.split(";")[0].trim().toLowerCase()
  const form = new FormData()
  if (essence === "application/x-www-form-urlencoded") {
    for (const [name, value] of new URLSearchParams(decoder.decode(bytes))) form.append(name, value)
    return form
  }
  const boundary = /boundary=(?:"([^"]+)"|([^;\s]+))/i.exec(type)
  if (essence !== "multipart/form-data" || boundary === null) throw new TypeError("The body is not form data.")
  const mark = encoder.encode("--" + (boundary[1] ?? boundary[2]))
  const blank = encoder.encode("\r\n\r\n")
  let at = indexOfBytes(bytes, mark, 0)
  while (at >= 0) {
    const start = at + mark.length
    // "--" after the boundary ends the form.
    if (bytes[start] === 45 && bytes[start + 1] === 45) break
    const next = indexOfBytes(bytes, mark, start)
    if (next < 0) throw new TypeError("The form's last part has no end.")
    const split = indexOfBytes(bytes, blank, start)
    if (split < 0 || split > next) throw new TypeError("A part of the form has no headers.")
    const headers = {}
    for (const line of decoder.decode(bytes.slice(start, split)).split("\r\n")) {
      const colon = line.indexOf(":")
      if (colon > 0) headers[line.slice(0, colon).trim().toLowerCase()] = line.slice(colon + 1).trim()
    }
    // The part ends before the CRLF that precedes the next boundary.
    const content = bytes.slice(split + blank.length, next - 2)
    const disposition = headers["content-disposition"] ?? ""
    const unescape = (text) => text.replaceAll("%0A", "\n").replaceAll("%0D", "\r").replaceAll("%22", "\"")
    const name = /[;\s]name="([^"]*)"/.exec(disposition)
    const filename = /[;\s]filename="([^"]*)"/.exec(disposition)
    if (name === null) throw new TypeError("A part of the form has no name.")
    if (filename === null) form.append(unescape(name[1]), decoder.decode(content))
    else form.append(unescape(name[1]), new File([content], unescape(filename[1]), { type: headers["content-type"] ?? "" }))
    at = next
  }
  return form
}

// ---- compression -------------------------------------------------------------------------------------------------

function codec(format, direction) {
  const handle = call(__std.compress.open, String(format), direction)
  return {
    transform: (chunk, controller) => {
      try {
        const out = call(handle.write, chunkBytes(chunk))
        if (out.length > 0) controller.enqueue(out)
      } catch (error) {
        // Close the handle if chunkBytes throws before the host sees the error.
        handle.close()
        throw error
      }
    },
    flush: (controller) => {
      const out = call(handle.finish)
      if (out.length > 0) controller.enqueue(out)
    },
    cancel: () => {
      handle.close()
    },
  }
}

class CompressionStream extends TransformStream {
  constructor(format) {
    super(codec(format, "compress"))
  }
}

class DecompressionStream extends TransformStream {
  constructor(format) {
    super(codec(format, "decompress"))
  }
}

// zip.create(entries) and zip.read(archive): entries are { name, data, mode }. Not a web standard.
const zip = {
  async create(entries) {
    const list = []
    for (const entry of entries) {
      list.push({ name: String(entry.name), data: entry.data === undefined ? undefined : chunkBytes(entry.data), mode: entry.mode })
    }
    return call(__std.zip.create, list)
  },
  async read(archive) {
    return call(__std.zip.read, chunkBytes(archive))
  },
}

// ---- bodies ------------------------------------------------------------------------------------------------------

// What a Request or a Response holds as its body: bytes that are all there, or a stream.
function bodyOf(init) {
  if (init === undefined || init === null) return { bytes: null, stream: null, type: null }
  if (typeof init === "string") return { bytes: encoder.encode(init), stream: null, type: "text/plain;charset=UTF-8" }
  if (init instanceof URLSearchParams) {
    return { bytes: encoder.encode(init.toString()), stream: null, type: "application/x-www-form-urlencoded;charset=UTF-8" }
  }
  if (init instanceof FormData) return { ...encodeForm(init), stream: null }
  if (init instanceof Blob) return { bytes: init._bytes.slice(), stream: null, type: init.type === "" ? null : init.type }
  if (init instanceof ReadableStream) {
    if (init.locked) throw new TypeError("The body's stream is locked.")
    return { bytes: null, stream: init, type: null }
  }
  const bytes = view(init)
  if (bytes !== undefined) return { bytes: bytes.slice(), stream: null, type: null }
  throw new TypeError("A body is a string, a URLSearchParams, a FormData, a Blob, an ArrayBuffer, a view of one or a ReadableStream.")
}

function setBody(owner, body) {
  hide(owner, "_bytes", body.bytes)
  hide(owner, "_stream", body.stream)
  hide(owner, "_native", null)
  hide(owner, "_abort", null)
  hide(owner, "_used", false)
}

function erroredStream(reason) {
  return new ReadableStream({
    start(controller) {
      controller.error(reason)
    },
  })
}

function watchBodyAbort(signal, handle) {
  // Hold no reference to the Response or native body while unread so dropping an unread
  // response does not pin its SuspendGuard on a long-lived AbortController.
  let activeHandle = handle
  let target = { state: "unread" }
  const detach = () => {
    if (target.state === "done") return
    target = { state: "done" }
    activeHandle = null
    signal.removeEventListener("abort", onAbort)
  }
  const onAbort = () => {
    const current = target
    const open = activeHandle
    detach()
    if (current.state === "streaming") {
      // Cancel the host reader before handle.abort() so StreamingResponse releases its SuspendGuard.
      current.release(true)
      try {
        open.abort()
      } catch {}
      for (const stream of current.streams) streamError(stream, signal.reason)
    } else {
      try {
        open.abort()
      } catch {}
    }
  }
  signal.addEventListener("abort", onAbort)
  return {
    signal,
    consuming() {
      if (target.state === "unread") target = { state: "consuming" }
    },
    streaming(stream, release) {
      if (target.state === "unread") target = { state: "streaming", streams: [stream], release }
    },
    track(stream) {
      if (target.state === "streaming") target.streams.push(stream)
    },
    detach,
  }
}

function bodyStream(owner) {
  if (owner._stream !== null) return owner._stream
  if (owner._native !== null) {
    if (owner._native.body === null || owner._native.body === undefined) return null
    const native = owner._native
    const abort = owner._abort
    owner._native = null
    if (abort !== null && abort.signal.aborted) {
      owner._abort = null
      native.body.cancel().catch(() => undefined)
      abort.detach()
      owner._stream = erroredStream(abort.signal.reason)
      return owner._stream
    }
    let reader = native.body.getReader()
    const release = (cancel) => {
      const current = reader
      reader = null
      if (current !== null && cancel) current.cancel().catch(() => undefined)
    }
    const stream = new ReadableStream({
      async pull(controller) {
        try {
          const current = reader
          if (current === null) return
          const { value, done } = await current.read()
          if (done) {
            release(false)
            if (abort !== null) abort.detach()
            controller.close()
          } else {
            controller.enqueue(value)
          }
        } catch (error) {
          release(false)
          if (abort !== null) abort.detach()
          controller.error(abort !== null && abort.signal.aborted ? abort.signal.reason : fix(error))
        }
      },
      cancel(reason) {
        if (abort !== null) abort.detach()
        const current = reader
        reader = null
        return current === null ? undefined : current.cancel(reason)
      },
    })
    owner._stream = stream
    if (abort !== null) abort.streaming(stream, release)
    return stream
  }
  if (owner._bytes === null) return null
  const bytes = owner._bytes
  owner._stream = new ReadableStream({
    start(controller) {
      controller.enqueue(bytes)
      controller.close()
    },
  })
  return owner._stream
}

async function bodyBytes(owner) {
  if (owner._used) throw new TypeError("The body was already read.")
  owner._used = true
  // A response nothing touched yet is read by the host in one go.
  if (owner._stream === null && owner._native !== null) {
    const native = owner._native
    const abort = owner._abort
    owner._native = null
    owner._abort = null
    if (abort !== null && abort.signal.aborted) {
      if (native.body !== null && native.body !== undefined) native.body.cancel().catch(() => undefined)
      abort.detach()
      throw abort.signal.reason
    }
    if (abort !== null) abort.consuming()
    try {
      const bytes = await wait(native.bytes)
      if (abort !== null && abort.signal.aborted) throw abort.signal.reason
      return bytes
    } catch (error) {
      if (abort !== null && abort.signal.aborted) throw abort.signal.reason
      throw error
    } finally {
      if (abort !== null) abort.detach()
    }
  }
  if (owner._stream === null) return owner._bytes === null ? new Uint8Array(0) : owner._bytes
  const chunks = []
  const reader = owner._stream.getReader()
  for (;;) {
    const { value, done } = await reader.read()
    if (done) break
    chunks.push(chunkBytes(value))
  }
  return concat(chunks)
}

function bodyUsed(owner) {
  return owner._used || (owner._stream !== null && owner._stream._disturbed)
}

// blob() and formData() of a Request or a Response: the body as a Blob of its content type, or as the form it holds.
async function bodyBlob(owner) {
  return new Blob([await bodyBytes(owner)], { type: owner.headers.get("content-type") ?? "" })
}

async function bodyForm(owner) {
  return decodeForm(await bodyBytes(owner), owner.headers.get("content-type"))
}

// ---- Request, Response, fetch ------------------------------------------------------------------------------------

class Request {
  constructor(input, init = {}) {
    const from = input instanceof Request ? input : null
    this.url = from !== null ? from.url : new URL(String(input)).href
    this.method = String(init.method ?? (from !== null ? from.method : "GET")).toUpperCase()
    this.headers = new Headers(init.headers ?? (from !== null ? from.headers : undefined))
    this.redirect = init.redirect ?? (from !== null ? from.redirect : "follow")
    this.signal = init.signal ?? (from !== null ? from.signal : null)
    // Not a web option. Where the secrets of the response are, which come back as secret handles: JSON paths, or a
    // RegExp (as fs.read takes them).
    hide(this, "_seal", init.seal ?? (from !== null ? from._seal : undefined))
    let body
    if (init.body !== undefined && init.body !== null) body = bodyOf(init.body)
    else if (from !== null) {
      if (bodyUsed(from)) throw new TypeError("The request's body was already read.")
      body = { bytes: from._bytes, stream: from._stream, type: null }
      from._used = from._bytes !== null || from._stream !== null
    } else body = bodyOf(null)
    if ((body.bytes !== null || body.stream !== null) && (this.method === "GET" || this.method === "HEAD")) {
      throw new TypeError("A " + this.method + " request has no body.")
    }
    if (body.type !== null && !this.headers.has("content-type")) this.headers.set("content-type", body.type)
    setBody(this, body)
  }
  get body() {
    return bodyStream(this)
  }
  get bodyUsed() {
    return bodyUsed(this)
  }
  async bytes() {
    return bodyBytes(this)
  }
  async arrayBuffer() {
    return buffer(await bodyBytes(this))
  }
  async text() {
    return decoder.decode(await bodyBytes(this))
  }
  async json() {
    return JSON.parse(decoder.decode(await bodyBytes(this)))
  }
  async blob() {
    return bodyBlob(this)
  }
  async formData() {
    return bodyForm(this)
  }
  clone() {
    if (bodyUsed(this)) throw new TypeError("The request's body was already read.")
    const copy = new Request(this.url, { method: this.method, headers: this.headers, redirect: this.redirect, signal: this.signal, seal: this._seal })
    if (this._stream !== null) {
      const [mine, theirs] = this._stream.tee()
      this._stream = mine
      copy._stream = theirs
    } else copy._bytes = this._bytes
    return copy
  }
}

class Response {
  constructor(body, init = {}) {
    const status = init.status === undefined ? 200 : Number(init.status)
    if (!Number.isInteger(status) || status < 200 || status > 599) throw new RangeError("A response's status is 200 to 599.")
    this.status = status
    this.statusText = init.statusText === undefined ? "" : String(init.statusText)
    this.headers = new Headers(init.headers)
    this.type = "default"
    this.url = ""
    this.redirected = false
    const held = bodyOf(body)
    if (held.type !== null && !this.headers.has("content-type")) this.headers.set("content-type", held.type)
    setBody(this, held)
  }
  get ok() {
    return this.status >= 200 && this.status < 300
  }
  get body() {
    return bodyStream(this)
  }
  get bodyUsed() {
    return bodyUsed(this)
  }
  async bytes() {
    return bodyBytes(this)
  }
  async arrayBuffer() {
    return buffer(await bodyBytes(this))
  }
  async text() {
    return decoder.decode(await bodyBytes(this))
  }
  async json() {
    return JSON.parse(decoder.decode(await bodyBytes(this)))
  }
  async blob() {
    return bodyBlob(this)
  }
  async formData() {
    return bodyForm(this)
  }
  clone() {
    if (bodyUsed(this)) throw new TypeError("The response's body was already read.")
    const copy = new Response(null, { status: this.status, statusText: this.statusText, headers: this.headers })
    copy.type = this.type
    copy.url = this.url
    copy.redirected = this.redirected
    const stream = bodyStream(this)
    if (stream !== null) {
      const [mine, theirs] = stream.tee()
      this._stream = mine
      copy._stream = theirs
      if (this._abort !== null) {
        copy._abort = this._abort
        this._abort.track(mine)
        this._abort.track(theirs)
      }
    }
    return copy
  }
  static json(data, init = {}) {
    const headers = new Headers(init.headers)
    if (!headers.has("content-type")) headers.set("content-type", "application/json")
    return new Response(JSON.stringify(data), { ...init, headers })
  }
  static error() {
    const response = new Response(null, { status: 200 })
    response.status = 0
    response.type = "error"
    return response
  }
}

// The host's live response as a Response.
function received(native, signal, handle) {
  const response = new Response(null, { status: 200, statusText: native.statusText, headers: native.headers })
  response.status = native.status
  response.type = native.type
  response.url = native.url
  response.redirected = native.redirected
  response._native = native
  if (signal !== null && native.body !== null && native.body !== undefined) {
    response._abort = watchBodyAbort(signal, handle)
  }
  return response
}

async function fetch(input, init) {
  const request = new Request(input, init)
  const signal = request.signal
  if (signal !== null && signal.aborted) {
    if (request._stream !== null) request._stream.cancel(signal.reason).catch(() => undefined)
    throw signal.reason
  }
  const streamed = request._stream !== null
  const handle = call(__std.fetch.open, {
    method: request.method,
    url: request.url,
    headers: [...request.headers],
    redirect: request.redirect,
    seal: request._seal,
    stream: streamed,
    body: streamed || request._bytes === null ? undefined : request._bytes,
  })
  request._used = true
  let uploadReader = null
  const stop = () => {
    handle.abort()
    if (uploadReader !== null) uploadReader.cancel(signal.reason).catch(() => undefined)
  }
  if (signal !== null) signal.addEventListener("abort", stop)
  let native
  try {
    let pumped
    if (streamed) {
      uploadReader = request._stream.getReader()
      const reader = uploadReader
      pumped = (async () => {
        try {
          for (;;) {
            const { value, done } = await reader.read()
            // The server may stop listening before the body ends. Its response says why.
            if (done || !call(handle.write, chunkBytes(value))) break
          }
          call(handle.close)
        } catch (error) {
          handle.abort()
          throw error
        } finally {
          uploadReader = null
        }
      })()
    }
    ;[native] = await Promise.all([wait(handle.head), pumped])
  } catch (error) {
    if (signal !== null && signal.aborted) throw signal.reason
    throw error
  } finally {
    if (signal !== null) signal.removeEventListener("abort", stop)
  }
  if (signal !== null && signal.aborted) {
    if (native.body !== null && native.body !== undefined) native.body.cancel().catch(() => undefined)
    throw signal.reason
  }
  return received(native, signal, handle)
}

// ---- crypto ------------------------------------------------------------------------------------------------------

class CryptoKey {
  constructor(id, type, algorithm, usages) {
    this.type = type
    this.extractable = false
    this.algorithm = algorithm
    this.usages = usages
    hide(this, "_id", id)
  }
}

const algorithmOf = (algorithm) => (typeof algorithm === "string" ? { name: algorithm } : algorithm)

// Key material, a message or a signature: bytes, or text that may hold a secret handle.
function material(value, what) {
  if (typeof value === "string") return value
  const bytes = view(value)
  if (bytes === undefined) throw new TypeError(what + " is an ArrayBuffer, a view of one, or a string that holds a secret handle.")
  return bytes
}

// What is made from a secret comes back as a secret handle and not as bytes, unless the algorithm says
// { seal: false } (not a web option): a digest of data that holds a handle, a signature of such data or with an HMAC
// key made from one. { seal: true } makes anything a handle.
const subtle = {
  // With { contentType } (not a web option) a handle in the data is written as fetch writes it into a body of that
  // type, so a body is hashed as it is sent.
  async digest(algorithm, data) {
    const made = call(__std.crypto.digest, algorithmOf(algorithm), material(data, "The data"))
    return typeof made === "string" ? made : buffer(made)
  },
  // The key stays in the host. Its material may be a secret handle, which is how a driver signs with a secret it
  // never holds.
  async importKey(format, keyData, algorithm, extractable, usages) {
    if (extractable === true) throw new DOMException("A key the host holds can't be extracted.", "NotSupportedError")
    const normalized = algorithmOf(algorithm)
    const id = call(__std.crypto.importKey, String(format), material(keyData, "Key material"), normalized)
    return new CryptoKey(id, format === "raw" ? "secret" : "private", normalized, [...(usages ?? [])])
  },
  // A signature with a key made from a secret, the next key of a chain of HMACs, comes back as a secret handle.
  async sign(algorithm, key, data) {
    if (!(key instanceof CryptoKey)) throw new TypeError("The key is a CryptoKey from importKey.")
    const signed = call(__std.crypto.sign, algorithmOf(algorithm), key._id, material(data, "The data"))
    return typeof signed === "string" ? signed : buffer(signed)
  },
  async verify(algorithm, key, signature, data) {
    if (!(key instanceof CryptoKey)) throw new TypeError("The key is a CryptoKey from importKey.")
    return call(__std.crypto.verify, algorithmOf(algorithm), key._id, material(signature, "The signature"), material(data, "The data"))
  },
}

const crypto = {
  subtle,
  getRandomValues(array) {
    const bytes = view(array)
    if (bytes === undefined || array instanceof Float32Array || array instanceof Float64Array) {
      throw new DOMException("getRandomValues fills an integer typed array.", "TypeMismatchError")
    }
    bytes.set(call(__std.crypto.random, bytes.length))
    return array
  },
  randomUUID() {
    return call(__std.crypto.uuid)
  },
  // Not a web function. A random string of "length" characters of "alphabet" that never enters the VM: what comes
  // back is a secret handle.
  randomSecret(length, alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789") {
    return call(__std.crypto.randomSecret, length, String(alphabet))
  },
  // Not a web function. Resolves with the message, which may hold secret handles, sealed to a 32-byte X25519 public
  // key as libsodium's crypto_box_seal seals it: a Uint8Array only the private key's holder opens. GitHub takes the
  // values of Actions secrets this way.
  async sealedBox(publicKey, message) {
    const key = view(publicKey)
    if (key === undefined) throw new TypeError("The public key is an ArrayBuffer or a view of one.")
    return call(__std.crypto.sealedBox, key, material(message, "The message"))
  },
}

// ---- env, fs, process, time --------------------------------------------------------------------------------------

const env = {
  // With { secret: true } the value comes back as a secret handle.
  get: (name, options) => call(__std.env.get, String(name), options),
}

const fs = {
  // Bytes, text with "utf8" or { encoding: "utf8" }, or a secret handle with { secret: true }. With { seal } the
  // file's secrets come back as handles and the rest as text: { seal: ["$.token"] } seals the values at those paths
  // of a JSON file (written again), and { seal: /key = (.+)/m } what each match's groups capture in a text file (its
  // whole match without groups).
  read: async (path, options) => wait(__std.fs.read, String(path), own(options, ["encoding", "secret", "seal"], "fs.read")),
  // Text or bytes, written through a temporary file. { mode } sets the file's mode.
  write: (path, data, options) => wait(__std.fs.write, String(path), typeof data === "string" ? data : chunkBytes(data), options),
  // [{ name, type }], sorted by name.
  list: (path) => wait(__std.fs.list, String(path)),
  // { type, size, mtimeMs, mode }, or null when nothing is there.
  stat: (path) => wait(__std.fs.stat, String(path)),
  // True when something was removed. { recursive: true } removes a directory with what it holds.
  remove: (path, options) => wait(__std.fs.remove, String(path), options),
}

const process = {
  // Runs [program, ...arguments] and resolves with { code, signal, stdout, stderr, truncated }. The child gets
  // exactly the environment of { env }. { cwd, stdin, timeoutMs } are optional. With { seal }, as fs.read takes it,
  // the secrets of what the command prints come back in stdout as handles: { seal: ["$.SecretAccessKey"] } for JSON,
  // a RegExp for text.
  exec: async (command, options) => {
    own(options, ["env", "cwd", "stdin", "timeoutMs", "seal"], "process.exec")
    // Input that isn't text goes as bytes, beside the options and not in a copy of them, which would read as other
    // options than the program gave.
    const stdin = options?.stdin
    const input = stdin === undefined || stdin === null || typeof stdin === "string" ? undefined : chunkBytes(stdin)
    return wait(__std.process.exec, [...command].map(String), options, input)
  },
}

const time = {
  // Milliseconds since the Unix epoch.
  now: () => __std.time.now(),
  sleep: (ms) => wait(__std.time.sleep, Number(ms)),
}

// ---- what a run gets ---------------------------------------------------------------------------------------------

const globals = {
  DOMException, AbortController, AbortSignal,
  ReadableStream, ReadableStreamDefaultReader, WritableStream, WritableStreamDefaultWriter, TransformStream,
  TextEncoderStream, TextDecoderStream,
  Blob, File, FormData,
}
if (has("fetch")) Object.assign(globals, { fetch, Request, Response })
if (has("crypto")) Object.assign(globals, { crypto, CryptoKey })
if (has("compression")) Object.assign(globals, { CompressionStream, DecompressionStream, zip })
if (has("env")) globals.env = env
if (has("fs")) globals.fs = fs
if (has("process")) globals.process = process
if (has("time")) globals.time = time

return globals
