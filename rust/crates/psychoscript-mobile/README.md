# psychoscript-mobile

PsychoScript for iOS and Android: UniFFI bindings over the `psychoscript` crate, with no JavaScript engine. A host
hands a program JSON and reads JSON back, or bytes in its own format ([Bytes instead of JSON](#bytes-instead-of-json)).
With the `gpu` feature (on by default) it also replays a live run's GPU canvases (`psychoscript-gpu`) on the device's
GPU (wgpu: Metal on iOS, Vulkan on Android) and presents them into the app's surfaces ([GPU canvases](#gpu-canvases)).

| | Swift | Kotlin |
| --- | --- | --- |
| Module / package | `import PsychoScript` | `com.anomalyco.psychoscript` |
| Native library | `PsychoScriptFFI.xcframework` (static) | `libpsychoscript_mobile.so` (JNA) |

A host with exports of its own (an encoder, its own GPU canvases) builds its own library that links this crate, and
ships it instead: the same API, in the same Swift module, from that library ([Building](#building)). OpenCode's widget
layer (the widget encoder, the `wgsl` shorthand's `ShaderCanvas`) is one: opencode `packages/widgets-rs`.

## API

```swift
let program = try Program(source: source)                       // inputName: "__input" by default
let out = try program.run(inputJson: #"{"n":21}"#, options: RunOptions(timeoutMs: 250))
```

```kotlin
val program = Program(source)                                   // inputName = "__input" by default
val out = program.run("""{"n":21}""", RunOptions(timeoutMs = 250uL))
```

- `Program(source, inputName = "__input")` compiles once. Fails with `Syntax`.
- `run(inputJson, options = RunOptions())` runs it: `inputName()` is a sync host function returning the input, and the
  result is the program's completion value (a top-level `return`'s, or the last expression statement's) as compact
  JSON, `undefined` as `null`. `RunOptions(timeoutMs?, maxOutputBytes?, maxHeapBytes?, programLines?)`: active-time limit, result
  size limit, heap cap and the program's own lines (Live runs), all off by default.
- `program.session(fieldsJson) -> RunSession` parses a JSON object once; `session.run(inputJson, options)` runs with
  those fields followed by `inputJson`'s own (a JSON object) as the input. The program sees the same input as
  `run` with the whole object (shared fields first). For inputs with a large part that doesn't change, keep a
  session holding it and send only the rest per run. That saves sending and parsing it on every run: on a Mac JVM
  (Android-style JNA) bench with 25.6 KB of shared fields, a trivial run went from ~400 to ~350 µs. Most of what
  remains is the VM turning the input into its own values, which every run pays.
- `PsychoScriptError` (Kotlin `PsychoScriptException`); `reason` is the message, `kind` the language's diagnostic kind,
  `line`/`column` 1-based in the source:
  - `Syntax(kind, reason, line, column)`: `ParseError`, or `UnsupportedSyntax` (which may surface only when a run
    reaches it).
  - `Runtime(kind, reason, line, column)`: `ExecutionFailure` (the reason starts with the thrown error's name, as
    `TypeError: ...`), `InvalidDataValue` (a result that isn't JSON data), or a host kind.
  - `Timeout(reason, timeoutMs)`, `OutputTooLarge(reason, maxOutputBytes)`, `InvalidInput(reason)` (input not JSON,
    `timeoutMs` 0).
  - `MemoryLimitExceeded(reason, maxHeapBytes)`: the run's heap went over `maxHeapBytes`. Sizes follow the language's
    model of what the program can still reach, not the process's memory.
Swift errors also get `.reason` on the enum. Kotlin exceptions' `message` lists every field.

### Bytes instead of JSON

A `ValueEncoder` writes what a program hands its host as bytes in the host's own format. The crate carries them and
knows nothing of the format. An encoder is Rust: a host's own crate that links this one implements `EncodeValues`
(with `EncodeStep` for a step and `EncodePosts` for a live run's posts), wraps it with `ValueEncoder::new`, and exports
a function returning it. Runs with an encoder pass program functions to the host as
markers (psychoscript `translate: { functions: "mark" }`), and run with the encoder's boundary value depth
(`EncodeValues::max_value_depth`, else the language's 256).

- **Checked before running.** `runBytes` and `startLive` with an encoder first let it check the program's first line
  (`EncodeValues::check`); a refused program doesn't run, and the call fails with `Runtime` of the encoder's kind and
  message.
- `program.runBytes(inputJson, encoder, options = RunOptions())`, also on `RunSession`, defines the host global
  `encoder.emitName()` beside the input function, and returns the bytes the encoder makes of what the program passed
  to the global and of the run's result (`EncodeStep`: `emit` per call, then `finish` with the result), instead of the
  result's JSON. `maxOutputBytes` limits the bytes. Failures (`Runtime`, by kind): a value the encoder can't write, of
  its kind, at the emit call when it threw there; a program error the emitted values make (`EncodeStep::failure`),
  whatever the run did after; and the run's own failures, as `run` has them.
- With `startLive(..., encoder:)` (and `LiveRun.restore(..., encoder:)`, with the same encoder), every post reaches
  `handler.onPostsBytes(messages)` as the encoder's bytes (`EncodePosts::post`), a wake-up's posts in one call, and
  `onPosts` is never called. `__host.post` returns what the encoder says. A post the encoder can't write throws at
  `__host.post` (`Reject`): a failure of the encoder's kind (uncaught, the run ends with `Failed(Runtime)` of that
  kind, located at the post), a value of its own for the program to catch, or the function `TypeError` below; or,
  for `Reject::End`, the run ends at once with `Failed(Runtime)` of its kind, no line. The encoder is also told of
  each message delivered and each one received, gives the run's input (`__input()`), may give the run its GPU
  (`EncodePosts::surfaces`, [GPU canvases](#gpu-canvases)), and what it keeps goes into a snapshot
  (`EncodePosts::save`, `load`).
- **An encoder may hold posts back** and hand them over later (a post rate, say): the crate asks it again when it
  says (`EncodePosts::next_due`: its timer wakes the waiting run, whose next poll hands them over), and takes all of
  them when the run ends, before `onExit`, unless `stop()` ended it (then they're dropped). The crate limits no post
  rate itself.
- A function (marker) in the argument of a host function the encoder doesn't handle, or where the encoder allows none
  (`fetch`'s request, what the encoder refuses), fails the call with the runtime's `TypeError`
  `Argument <n> to <name> contains a function, which cannot be passed to the host.` at the call, as it does without
  an encoder: a real `TypeError` the program can catch, located at the call when uncaught.

## Live runs

`program.startLive(inputJson, handler, options = LiveOptions(), transport = nil, encoder = nil)` runs the program on a thread of
its own until it returns or is stopped. Beside its input function it gets `__host`:

| Function | Kind | |
| --- | --- | --- |
| `__host.post(message)` | sync | `handler.onPosts([json, ...])`, a wake-up's posts in one call (`onPostsBytes` with an encoder) |
| `await __host.receive()` | async | the next message `deliver(json)` queued, in order |
| `await __host.sleep(ms)` | async | resolves after `ms` of running time (clamped to >= 0) |
| `__host.now()` | sync | ms of running time, paused time left out |
| `await __host.fetch(request)` | async | HTTPS through the app's `FetchTransport` (below) |

- `LiveHandler` (callback interface): `onPosts(messagesJson)` gets every post of one wake-up of the program, in
  order, in one call, as soon as the program waits again (or ends). A live frame that draws and then asks for the next
  frame costs one callback, not two. `onPostsBytes(messages)` replaces `onPosts` for a run with an encoder (above);
  implement it as a no-op otherwise. `onWarning(message)` comes in its own call: a `fetch` the crate denies, once per denial as the program gets it,
  `CapabilityDenied: <reason>` (no https capability, a host not declared, a local address outside `allowLocalNetwork`,
  credentials in the URL, ...), for the app to log in dev mode (the crate logs nothing). Both run on the run's thread: hand
  them to the UI thread and return. `onExit(LiveExit)` runs once on the run's thread:
  `Finished(resultJson)`, `Failed(error)` (`SliceBudget`, `Runtime`, ...), or `Stopped`. `onGpuCanvas(key, state)`
  tells a run's GPU canvas states ([GPU canvases](#gpu-canvases)); implement it as a no-op otherwise.
- `LiveOptions(sliceBudgetMs = 50, httpsHosts = nil, allowLocalNetwork = false, maxHeapBytes = nil, programLines =
  nil)`. The crate limits no post rate: an encoder may (above).
  - **Program lines:** `programLines` (also in `RunOptions`), `ProgramLines(first, last)`, are the source's lines
    that are the program's own; the rest is the host's code around it (a prelude, the entry call). An error raised
    there, or by a host function called from there, is at the nearest line of the program, a GPU batch's error at
    the program's line that posted it (psychoscript's `Runtime::program_lines`).
  - **Slice budget:** a run computing past the budget without waiting is stopped with `SliceBudget`. Only the VM's
    own execution counts, in its thread's CPU time, so time the OS doesn't schedule the thread (a loaded device, a
    paused emulator) isn't compute: not the time it waits on pending host calls (several at once included), and not time
    inside host code on its thread (`post`, `now`, the input function, polls of host calls, and the handler's
    callbacks, however long the app takes in them). Pausing doesn't change the accounting. A run that reaches a wait
    while paused (its calls are held by the pause) answers the check from there and counts as at rest. A run still
    computing while paused is stopped as it would be otherwise. On resume, the program's next stretch starts a fresh
    budget, so the paused time never counts. Don't "reset" the stretch on pause: a loop that never waits would then
    run unchecked. The language can't
    time-slice a VM, so the crate has psychoscript's suspender stop the run at its next step, which works inside tight
    loops. A timer checks each stretch of compute; past the budget it probes the run by waking its pending host calls,
    which the VM polls as soon as it waits and can't while it computes. An unanswered probe (30 ms grace) means the run
    is still computing.
  - **Heap:** `maxHeapBytes` caps the run's heap: over it the run ends with `Failed(MemoryLimitExceeded)`. The
    crate sets no default: pass it.
    A snapshot keeps the cap it ran with.
- `deliver(json)`, `pause()`, `resume()`, `snapshot()`, `stop()`, `isRunning()`, `attachSurface(key, surface, width,
  height)`, `detachSurface(key)` ([GPU canvases](#gpu-canvases));
  `LiveRun.restore(snapshot, handler, inputName = "__input", options = LiveOptions(), transport = nil, encoder = nil)`.
  - Android, frames without JSON: `LiveFrames(run)` (Kotlin) takes a reference to the run once; each
    `frames.deliver(t, dt, width, height, scale, pointer, pointerX, pointerY, pointerDown, dark, fullscreen, close,
    closeX, closeY, closeWidth, closeHeight)` queues the message `deliver` would for
    `{"type":"frame","frame":{t, dt, width, height, scale, pointer: {x, y, down} | null, dark, fullscreen,
    close: {x, y, width, height} | null}}`, in order with the other messages, through one JNI call (no string, no
    UniFFI call); `InvalidState` once the run ended. Its `Float`s are passed exactly (`toDouble()`), not rounded to
    the decimals a JSON text would print. `frames.close()` when the run ends.
  - `pause()`: no frames, messages or timers reach the program. `sleep` timers freeze with their remaining time,
    `now()` stops, delivered messages and finished fetches are held, and nothing is scheduled. A stretch of compute in
    progress finishes first (within the slice budget). After that it costs no CPU (measured: 0 ms over 2 s).
  - `resume()`: the program's next `receive` is `{ type: "resumed", pausedMs }`, before anything delivered meanwhile.
    A program waiting in `sleep` or `fetch` finishes that first.
  - `snapshot()`: for a run paused a while (over 30 s, or when the OS asks for memory). It saves the paused run's state
    (psychoscript `suspend`), ends its thread and frees its VM, and returns the bytes. `resume()` continues it here;
    `LiveRun.restore` continues it in a later process of the same build, with input, running time and timers. Messages
    delivered but not yet received stay in the old run. It fails with `Snapshot` while a `fetch` is in flight: then
    `stop()` and start again later.
  - `stop()`: doesn't block. A waiting run wakes to an interrupt; a computing one is suspended at its next step.
    Dropping the `LiveRun` stops it.

### fetch

`options.httpsHosts` is the `https` capability: exact names, `*.` suffixes (not the bare domain), or `*`,
each optionally with a `:port` (`localhost:4097`) that then must match. Without it, or without a transport, every
fetch rejects with `CapabilityDenied`. The program passes `{ url, method?, headers?, body? | body64? }` and gets
`{ status, url, headers, body | body64 }`: the body is text when it's UTF-8, else base64. Headers come lowercased,
with repeats joined and `set-cookie` dropped. Rejections are errors with `kind` (`CapabilityDenied`, `Network`,
`Timeout`, `TooLarge`, `RateLimited`) and `message`, located at the `fetch` call; uncaught, the run fails with
`Runtime` of that kind.

The crate enforces:
- `https:` only, and no credentials in the URL.
- The host must be on the list, checked again on every redirect. The crate follows redirects itself, at most 5, and
  turns 303 (and 301/302 after POST) into GET.
- Methods GET, POST, PUT, PATCH, DELETE and HEAD.
- `Cookie`, `Host`, `Content-Length` and hop-by-hop request headers are dropped.
- Request body at most 256 KB, response body at most 2 MB, 15 s per fetch with its redirects included.
- At most 4 fetches in flight and 10 a second per run.
- No loopback, private, link-local, CGNAT, multicast or reserved destination, checked against the address the
  transport connects to:
  - **Resolve once:** the crate resolves the host itself (a literal IP as is) and checks every address. The transport
    gets them in `request.addresses` and must connect to one of them: OkHttp with a `Dns` that returns them (below),
    so DNS rebinding can't redirect the connection.
  - **Check again:** the address the transport reports in `remoteAddress` is checked before the program sees the
    response.
  - **iOS limitation:** URLSession resolves names itself and can't be told which address to use. The Swift sample
    reports the address it connected to (transaction metrics), so a rebound response never reaches the program.
    The request has still been sent by then.

**Dev mode** (`LiveOptions.allowLocalNetwork`, default off; on only in debug builds or by the user's choice, e.g. a
debug-settings toggle) also allows loopback, private (RFC 1918, CGNAT, IPv6 unique local) and link-local
destinations, and plain `http:` to them (never to a public address), still only for declared hosts, e.g.
`["localhost:4097"]`. iOS: plain `http:` also needs `NSAppTransportSecurity` / `NSAllowsLocalNetworking` in the
debug build's Info.plist, and local addresses need `NSLocalNetworkUsageDescription`.

The transport carries one exchange and doesn't follow redirects. It uses an ephemeral session: no cookies, cache,
credential store or client certificates. It calls `completion.succeed(...)` or `completion.fail(...)` once, from any
thread.

```swift
final class URLSessionTransport: NSObject, FetchTransport, URLSessionDataDelegate, @unchecked Sendable {
    private struct Exchange {
        let request: FetchRequest
        let completion: FetchCompletion
        var data = Data()
        var remote: String?
    }
    private lazy var session: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.httpCookieStorage = nil
        config.httpShouldSetCookies = false
        config.urlCredentialStorage = nil
        config.urlCache = nil
        return URLSession(configuration: config, delegate: self, delegateQueue: nil)
    }()
    private var exchanges: [Int: Exchange] = [:]   // by task identifier
    private var tasks: [UInt64: URLSessionTask] = [:]
    private let lock = NSLock()

    func start(request: FetchRequest, completion: FetchCompletion) {
        guard let url = URL(string: request.url) else { return completion.fail(message: "bad URL") }
        var r = URLRequest(url: url, timeoutInterval: Double(request.timeoutMs) / 1000)
        r.httpMethod = request.method
        r.httpBody = request.body
        for h in request.headers { r.setValue(h.value, forHTTPHeaderField: h.name) }
        let task = session.dataTask(with: r)
        lock.withLock {
            exchanges[task.taskIdentifier] = Exchange(request: request, completion: completion)
            tasks[request.id] = task
        }
        task.resume()
    }

    func cancel(id: UInt64) {
        lock.withLock { tasks.removeValue(forKey: id) }?.cancel()
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        let over = lock.withLock { () -> Bool in
            guard var e = exchanges[dataTask.taskIdentifier] else { return false }
            e.data.append(data)
            exchanges[dataTask.taskIdentifier] = e
            return e.data.count > Int(e.request.maxResponseBytes)
        }
        if over { dataTask.cancel() }   // the crate reports TooLarge
    }

    // The address it actually connected to, which the crate checks.
    func urlSession(_ session: URLSession, task: URLSessionTask, didFinishCollecting metrics: URLSessionTaskMetrics) {
        let remote = metrics.transactionMetrics.last?.remoteAddress
        lock.withLock { exchanges[task.taskIdentifier]?.remote = remote }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        guard let e = lock.withLock({ () -> Exchange? in
            tasks.removeValue(forKey: exchanges[task.taskIdentifier]?.request.id ?? 0)
            return exchanges.removeValue(forKey: task.taskIdentifier)
        }) else { return }
        let over = e.data.count > Int(e.request.maxResponseBytes)
        guard let http = task.response as? HTTPURLResponse, error == nil || over else {
            return e.completion.fail(message: error?.localizedDescription ?? "no response")
        }
        let headers = http.allHeaderFields.map { HttpHeader(name: "\($0.key)", value: "\($0.value)") }
        e.completion.succeed(response: FetchResponse(
            status: UInt16(http.statusCode), headers: headers, body: e.data, remoteAddress: e.remote))
    }

    // The crate checks and follows redirects.
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }

    // Server trust as usual; no client certificates or HTTP auth.
    func urlSession(_ session: URLSession, task: URLSessionTask, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        completionHandler(challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust
            ? .performDefaultHandling : .cancelAuthenticationChallenge, nil)
    }
}
```

```kotlin
class OkHttpTransport : FetchTransport {
    private val client = OkHttpClient.Builder()
        .followRedirects(false).followSslRedirects(false)        // the crate checks and follows redirects
        .cookieJar(CookieJar.NO_COOKIES)
        .build()
    private val calls = ConcurrentHashMap<ULong, Call>()

    override fun start(request: FetchRequest, completion: FetchCompletion) {
        val url = request.url.toHttpUrl()
        // Connect only to the addresses the crate resolved and checked (literals: no lookup). Other names (a proxy)
        // resolve as usual.
        val checked = request.addresses.map { InetAddress.getByName(it) }
        val type = request.headers.firstOrNull { it.name == "content-type" }?.value?.toMediaTypeOrNull()
        val body = request.body?.toRequestBody(type)
            ?: if (HttpMethod.requiresRequestBody(request.method)) ByteArray(0).toRequestBody(type) else null
        val builder = Request.Builder().url(url).method(request.method, body)
        request.headers.forEach { builder.addHeader(it.name, it.value) }
        val call = client.newBuilder()
            .dns { host -> if (host == url.host) checked else Dns.SYSTEM.lookup(host) }
            .callTimeout(request.timeoutMs.toLong(), TimeUnit.MILLISECONDS)
            .build()
            .newCall(builder.build())
        calls[request.id] = call
        call.enqueue(object : Callback {
            override fun onFailure(call: Call, e: IOException) {
                calls.remove(request.id); completion.fail(e.message ?: "network error")
            }
            override fun onResponse(call: Call, response: Response) {
                calls.remove(request.id)
                response.use {
                    val max = request.maxResponseBytes.toLong() + 1       // one more: the crate reports TooLarge
                    val source = it.body.source().apply { request(max) }
                    val bytes = source.buffer.readByteArray(minOf(source.buffer.size, max))
                    completion.succeed(FetchResponse(it.code.toUShort(), it.headers.map { (n, v) -> HttpHeader(n, v) }, bytes, null))
                }
            }
        })
    }

    override fun cancel(id: ULong) { calls.remove(id)?.cancel() }
}
```

## Threading and cost

`Program` and `LiveRun` are `Send + Sync`. Each live run has one thread (1 MB of stack reserved, ~136 KB resident
while idle with a small program), one timer thread shared by all, and a short-lived thread per `fetch` and per budget
stop. `run`s may come from any thread, concurrently too: each run gets its own VM over the shared
compiled program. A run is synchronous, so keep it off the main thread when it can be slow. In Kotlin, `Program` is
`AutoCloseable`: `close()` frees it right away, rather than when the GC cleaner gets to it.

What one `run` copies:

1. The input string, encoded once by UniFFI into a Rust-owned buffer that becomes the Rust `String` without another
   copy.
2. Parsed straight into the language's host value (no `serde_json::Value` in between); the first `__input()` call
   hands it over whole, and later calls parse the kept text again.
3. The VM's own values for it, the run's heap, and a small `Runtime` (a few allocations).
4. The result, as the language crate builds it (VM value, then its JSON data), written once as a JSON string that
   becomes UniFFI's return buffer without a copy, and is decoded once into a Swift/Kotlin string.

Logs (`console.log`) are kept for the run and dropped; the timeout bounds them.

## GPU canvases

With feature `gpu` (on by default), a live run replays its GPU canvases itself (`psychoscript-gpu`, whose README is the
contract: batches, canvas size, limits, host checks, errors and device loss): the app attaches a surface per canvas and
shows placeholders; batches, WebGPU, shader translation and presenting are this crate's.

A run has a GPU when its encoder gives it one: the encoder's live posts make a `gpu::LiveGpu` (`LiveGpu::new(ctx)`),
return it from `EncodePosts::surfaces`, and hand it what the program posts, in the order it posted it: `batch(ops,
bytes)` (or `shape_error` for a batch that isn't one), `end_frame()` at each frame request, `canvases(keys)` for the
canvases the program may draw (the host's keys), and `resize(key, width, height)` for the size the program received;
`due()` when the run asks for what is due, `finish()` as the run ends and `ended()` once it ended. `input()` is what to
tell the program of its GPU, `{ available, format }`, for the encoder to put in the run's input; `saved()` and
`restored(last, keys, stops)` carry its GPU through a snapshot. `LiveGpu` tells the program the rest through the run's
messages:

- `{ type: "canvas", key, width, height }`: the size of a canvas the app attached (clamped, `clamp_size`), when it
  changes;
- `{ type: "gpu", lost: reason, message? }`: a device loss, before the app is told, and as a restored run starts.

A host's own GPU canvases, outside a run, use the same device (`gpu::device`) and presenter (`gpu::present`, an
`Attached` surface per canvas).

- **The device:** one per app, shared by every run's GPU and the host's own canvases, made when first needed (a run's
  `LiveGpu`, or `gpu::device::prepare`), never for steps, on a thread of its own: a live run's `__input()` doesn't
  wait for it, and what the program posts meanwhile replays once it is there. Metal on iOS; Vulkan 1.1 or newer on
  Android 15 or newer (API 35 and up), else none. On the iOS Simulator only, whose GPU is under some of the
  `psychoscript-gpu` limits (`max_inter_stage_shader_variables` 15), the device has the Simulator's where they fall
  short (said once on stderr), and a program over them gets wgpu's validation error there; real devices have the
  crate's. `input()`'s `format` is `bgra8unorm` on iOS, `rgba8unorm` on Android. While the device is still being made,
  `available` is `true` (where the platform has a GPU); if it then can't be made, the canvases go `unavailable` and the
  program gets `{ type: "gpu", lost: "unknown", message }`, as on a device loss (its device and handles are gone, and
  what it posts is dropped). Once it is known there is none, runs get `available: false`. After a device loss the
  crate makes a new device, tells the program (`{ type: "gpu", lost }`) and replays on it; what the program posted
  before it learned of the loss is dropped quietly. A run restored from a snapshot is a device loss too: the program
  gets `{ type: "gpu", lost: "unknown" }` before it runs on, batches naming handles from before are dropped, and the
  canvases an error stopped stay stopped (the app is told again, with `report` false); with no device, every canvas
  is `unavailable`.
- **Surfaces:** `GpuSurface.metal(layer)` (Swift, a `CAMetalLayer`, retained while the surface lives; Rust/FFI
  `GpuSurface.metalLayer(pointer:)`), `PsychoScriptGpu.surface(surface)` (Kotlin, an `android.view.Surface`, e.g.
  `SurfaceHolder.surface` in `surfaceCreated`; it holds the `ANativeWindow` until the `GpuSurface` is dropped).
- **`liveRun.attachSurface(key, surface, width, height)`:** the GPU canvas `key` is presented into `surface`, `width`
  × `height` physical pixels (its view's size × scale). The program gets that size, clamped to 4096 a side with the
  aspect kept, before its next frame; a clamped canvas is scaled to the surface. Call it again with the new size when
  the view's size changes (or with a new surface). A surface not laid out yet (a side 0) is attached, but the program
  gets its size only once both sides are positive. A run without a GPU ignores it.
- **`liveRun.detachSurface(key)`:** before the surface goes (Android `surfaceDestroyed`, an iOS view leaving its
  window): once it returns (it waits for a present in progress, at most a frame), the surface is never touched again.
- **`handler.onGpuCanvas(key, state)`:** `key` the canvas, or `nil` for every GPU canvas of the run (now and later).
  On the run's thread, like the other callbacks. Show the surface for `live`, the canvas's placeholder for anything
  else:
  - `live(opaque)`: it has an image. `opaque` is whether the program configured its context `alphaMode: "opaque"`
    (the default) rather than `"premultiplied"`: no transparency (Android: `TextureView.setOpaque(opaque)`). Told as
    the canvas goes live, and again only if a reconfigure changes it;
  - `unavailable(reason)`: no GPU here (a client error, nothing to report). `reason` says why, worked out once when
    the canvases go unavailable: the Android version (`GPU canvases need Android 15 or newer (API 35), not API
    34`), no Vulkan adapter (wgpu's text), the GPU's Vulkan version, each limit under the crate's with the GPU's value
    and the one needed (`the GPU (Mali-G715, Vulkan, driver ...) is under the spec's limits:
    maxStorageBuffersPerShaderStage 4 (needs 8)`), or wgpu's error making the device;
  - `stopped(kind, message, report, line, column)`: an error stopped it for the rest of the run, with `message`, a
    batch's error at the line and column of the post that carried it (else none). `report` once per
    error (`kind` `program`: report it, phase `gpu`); `kind` `client` (a driver failure, out of GPU memory, a GPU hang
    or timeout, below, a surface that failed or was lost: attach a new one; one that can't be configured says what was
    asked, its size, format, alpha and present mode, and wgpu's error);
  - `lost(reason)`: the device was lost (`reason` wgpu's: `the GPU device was lost (unknown): ...`); `live` again when
    the program draws on the new one. A canvas an error stopped isn't told `lost`: it stays stopped.

  Each `reason` and a client error's `message` are worked out once, when the state changes, never per frame, batch or
  call; the crate logs nothing. In a dev mode, log them and show them under the placeholder; otherwise ignore them.
- **Threading:** batches replay on the run's thread, with the program's bytes in place (no copy, nothing crosses to
  Swift or Kotlin); a thread of the run's own presents (one copy of the canvas into the surface's next texture, or a
  scaled draw), so a slow, hidden or detached surface never holds up the run. Presents beyond the surface's rate are
  skipped. `attachSurface` never blocks (a new size or surface applies at the next present); `detachSurface` waits
  only for a present in progress.
- **Heavy GPU work** (`psychoscript-gpu`, GPU hang): a run's batch replays once the GPU is done with the one before its
  last, so the GPU draws a frame while the next replays, and a program whose frames take the GPU longer than the
  display's waits for it on its own thread, with at most one batch queued behind the GPU. Work still unfinished 250 ms
  after its submit stops the canvases it draws into: `stopped(client, "the GPU work hung; the canvas is stopped")`.
  Apple's GPUs stop work themselves sooner (after 0.05 to 0.6 s on an M5 Max) and fail what follows it on the queue:
  with the vendored wgpu-hal (`rust/vendor/`, gfx-rs/wgpu#10875; stock wgpu-hal counts such work finished and tells
  nothing) that loses the device: every run gets `lost` and draws again on a new one. A loss with a run's GPU work in
  flight is a strike against it; a second within 30 s stops every canvas of the run, the same `stopped(client, "the
  GPU work hung; the canvas is stopped")`, so a program can't keep resetting the GPU. The app's thread never waits on
  any of it. On the iOS Simulator only, such a timeout can bring down the Simulator's Metal host, which then kills the
  app (`OS_REASON_METAL`, "Connection to SimMetalHost ... lost"), or leave other Metal work of the process stuck.
- **The Metal fix is the app's to apply.** A `[patch]` applies only in the workspace that declares it, never to a
  crate's dependents, and the published crate can't carry the vendored copy. So an app or host library that links
  this crate (from crates.io or by git) patches `wgpu-hal` itself in its own workspace, to a copy with the fix:
  `[patch.crates-io] wgpu-hal = { git = "https://github.com/anomalyco/psychoscript", rev = "<rev>" }` (cargo finds
  `rust/vendor/wgpu-hal` there), as opencode's `packages/widgets-rs` does, or a fork with the same fix. Without it,
  stock wgpu-hal builds and runs, but a Metal timeout doesn't lose the device.

```swift
let surface = try GpuSurface.metal(metalView.layer as! CAMetalLayer)
run.attachSurface(key: "scene", surface: surface, width: UInt32(w * scale), height: UInt32(h * scale))
// view leaving: run.detachSurface(key: "scene")
func onGpuCanvas(key: String?, state: GpuCanvasState) { DispatchQueue.main.async { ui.gpu(key, state) } }
```

```kotlin
override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
    run.attachSurface("scene", PsychoScriptGpu.surface(holder.surface), width.toUInt(), height.toUInt())
}
override fun surfaceDestroyed(holder: SurfaceHolder) = run.detachSurface("scene")
```

## Building

```sh
rust/crates/psychoscript-mobile/scripts/build-ios.sh <out>        # macOS + Xcode -> <out>/PsychoScript (Swift package)
ANDROID_NDK_HOME=… rust/crates/psychoscript-mobile/scripts/build-android.sh <out>
                                                                  # -> <out>/jniLibs, <out>/kotlin
```

Both need the toolchain in `rust/rust-toolchain.toml` with the targets they name (`rustup target add …`), and
`cargo install cargo-ndk` for Android. They write `<out>/REVISION` (the repository and commit) and copy this README.
`FEATURES=--no-default-features` builds the language alone, without GPU canvases (no wgpu) or the ICU4X CLDR tables
for `Intl`-style locale formatting and collation (~5 MB of read-only data); pass `--features gpu` or
`--features locale` to re-enable either independently.

**A host's own library.** A crate that links this one and adds UniFFI exports of its own (it calls
`uniffi::setup_scaffolding!`, has a `cli` feature and the `uniffi-bindgen` and `uniffi-bindgen-swift` binaries, as
this crate does) builds with the same scripts, from its own workspace: `CRATE=<its package>`, `ROOT=<its Cargo
workspace>`, `REPO=<its repository's name, for REVISION>`, `README=<its README, copied instead of this one>`. iOS: the
same `PsychoScript` package, one Swift file per crate's bindings in the one module (its `uniffi.toml` names the module
`PsychoScript` and the FFI module `PsychoScriptFFI`, with an `ffi_module_filename` of its own). Android:
`lib<its lib>.so`, with this crate's Kotlin bindings (which load the library they were made from) and its own beside
them, in the package its `uniffi.toml` names.

### In an app: pin a rev, build into a gitignored directory

```sh
# scripts/psychoscript.sh in the app; .psychoscript/ and Vendor/PsychoScript/ in .gitignore
REV=<commit on anomalyco/psychoscript>
[ -d .psychoscript ] || git clone https://github.com/anomalyco/psychoscript .psychoscript
git -C .psychoscript fetch origin "$REV" && git -C .psychoscript checkout --detach "$REV"
.psychoscript/rust/crates/psychoscript-mobile/scripts/build-ios.sh Vendor/PsychoScript         # iOS
# Android: ANDROID_NDK_HOME=… .psychoscript/rust/crates/psychoscript-mobile/scripts/build-android.sh vendor/psychoscript
```

- iOS: add the local package `Vendor/PsychoScript/PsychoScript` (Xcode › Add Package Dependencies › Add Local…, or
  `.package(path: "Vendor/PsychoScript/PsychoScript")`) and its product `PsychoScript` to the app target.
- Android: `android { sourceSets["main"].jniLibs.srcDir("…/vendor/psychoscript/jniLibs") }`, add
  `…/vendor/psychoscript/kotlin` as a Kotlin source dir (`sourceSets["main"].kotlin.srcDir(...)`), and
  `implementation("net.java.dev.jna:jna:5.17.0@aar")`. With R8: keep `com.sun.jna.**` and
  `com.anomalyco.psychoscript.**` (and a host library's own package), and `-dontwarn java.awt.**`.

An app that ships a host's own library builds that instead, with the host's scripts; the package and the steps above
are the same.
