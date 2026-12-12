# psychoscript-std

The standard library for [PsychoScript](https://github.com/anomalyco/psychoscript) drivers: the web's shapes over
what the host can do, plus the few things a program needs that the web never had.

It is one `Std` that an embedder installs as a `psychoscript::Extension`. It names no cloud, no wire protocol
above HTTP and no credential format: what JavaScript can do, a driver does in JavaScript.

## What it provides

- **fetch**: `fetch`, `Request`, `Response`, `Headers`, `Blob`, `File`, `FormData`, `AbortController` and
  `AbortSignal`, `ReadableStream`, `WritableStream`, `TransformStream`, `TextEncoderStream` and
  `TextDecoderStream`, shaped after the WinterTC Minimum Common API: HTTP and HTTPS, streaming request and
  response bodies, and forms as multipart bodies.
- **crypto**: `crypto.getRandomValues`, `crypto.randomUUID` and `crypto.subtle` (digest, HMAC, RSA and ECDSA
  signing and verification), with keys the VM never holds, and libsodium's sealed boxes (`crypto.sealedBox`), which
  encrypt a secret to a public key in the host.
- **CompressionStream** and **DecompressionStream** (gzip, deflate, deflate-raw) and `zip` archives.
- **env**, **fs** (`read`, `write`, `list`, `stat`, `remove`), **process** (`exec`) and **time** (`now`,
  `sleep`), which have no web standard and stay as small as they can.
- **Scopes**: `FsScope` confines `fs` operations (and `process.exec`'s working directory) to roots, refusing
  symbolic links that lead out of them; omit `Part::Process` with `Std::without_parts` when sandboxing untrusted
  code. `HttpScope` names the hosts `fetch` may reach and, by default, refuses loopback, private, link-local and
  metadata addresses. Together with the parts, the environment names and the working directory they make a deterministic
  scope digest, which a snapshot carries as the run's host identity.
- **Handle-aware secrets**: a secret is a handle in the VM and bytes only in the host. Whatever leaves the process
  has its handles revealed on the way out, in the encoding the text around them takes (`Syntax`), and what comes in
  can be sealed as a handle instead, whole or in part (see Secrets).

Every module is also a bare alias of its global, so `import fs from "std:fs"` and `fs` are the same object, and
the parts a build has are the modules it answers to.

## Quickstart

```rust
use psychoscript::Runtime;
use psychoscript_std::{Host, Std};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The whole library over the current directory: the system clock, in-memory secrets, no environment.
    let std = Std::new(Host::new("."))?;
    let runtime = Runtime::make()
        .clock(std.clock_provider())
        .extension(std);

    let outcome = runtime.execute(
        r#"
        import fs from "std:fs";
        fs.write("hello.txt", "hello");
        fs.read("hello.txt", "utf8");
        "#,
    );
    let _ = outcome;
    Ok(())
}
```

`clock_provider` is the clock the library's `time` reads, so `Date.now()` and `time.now()` agree.

As an extension the library contributes its host globals, the `std:*` module aliases and its precompiled boot
modules, so the JavaScript half is compiled and interpreted once per runtime. A host that installs the globals
itself starts each program with `Std::BOOT` (`"__std_boot();"`) instead.

`Host` is built with `Host::new(cwd)` and refined with `with_env`, `with_clock`, `with_secrets`,
`with_user_agent`, `with_fs_scope` and `with_http_scope`:

```rust
use psychoscript_std::{FsScope, Host, HttpScope, Std};

let host = Host::new("/srv/plugin")
    .with_fs_scope(FsScope::roots(["/srv/data"]))
    .with_http_scope(HttpScope::scoped().allow_hosts(["api.example.com", "*.example.com"]));
let std = Std::new(host)?;
```

## Secrets

A secret is a handle in the VM and bytes only in the host: a piece of text that stands for the secret, made by the
embedder's `Secrets` (`MemorySecrets` by default). A program passes it around like any text. Whatever leaves the
process (a request's URL, headers and body, a file, a command's arguments, environment and input) has its handles
revealed on the way out, and what a program reads can have its secrets sealed on the way in:

| What the program reads | What comes in as handles |
| --- | --- |
| `env.get(name, { secret: true })`, `fs.read(path, { secret: true })` | the whole value |
| `fs.read(path, { seal })`, `fetch(url, { seal })` | what the `seal` names; the rest is plain text |
| `process.exec(command, { seal })` | what the `seal` names in what the command prints (`stdout`) |

A `seal` is a list of JSON paths or a RegExp:

- `{ seal: ["$.accessToken", "$.items[*].secret"] }`: the text is a JSON document, and every value at or under each
  path becomes a handle, a string as its text and a number or a boolean as its JSON. A path is `$` and then keys
  (`.key`), indexes (`[0]`) and every member (`.*`, `[*]`), so `$[*].secret` reaches into a document that is
  an array; one that names nothing seals nothing, so name a secret's path exactly. Paths that overlap seal each
  value once. What comes back is the document written again, for `JSON.parse`.
- `{ seal: /^aws_secret_access_key\s*=\s*(.+)$/m }`: the text is UTF-8, and what each match's groups capture
  becomes a handle, or the whole match when the pattern has no groups. Every match counts, whatever the flags, and
  a capture of nothing seals nothing. What comes back is the text with a handle where each capture was. The pattern
  runs in the host, off the run's thread and with no step budget, so the run's timeout doesn't stop one that
  backtracks for long: a program that takes its patterns from someone it doesn't trust should not pass them here.

```js
// A login cache: the token is a secret, when it expires isn't.
const login = JSON.parse(await fs.read(cacheFile, { seal: ["$.accessToken"] }))
if (Date.parse(login.expiresAt) < Date.now()) throw new Error("the login expired")
await fetch(portal, { headers: { authorization: "Bearer " + login.accessToken } })
```

```js
// A credential_process prints its keys as JSON: the secret key and the session token are secrets.
const ran = await process.exec(["sh", "-c", command], { env, seal: ["$.SecretAccessKey", "$.SessionToken"] })
if (ran.code !== 0) throw new Error(ran.stderr)
const { AccessKeyId, SecretAccessKey, SessionToken, Expiration } = JSON.parse(ran.stdout)
```

A command's output is sealed as the command printed it, before what went in is taken out of it: a secret the command
was given and prints where the seal names is sealed as the secret, not as `[secret]`. What went in is taken out of
the rest and never out of a handle the seal made: for paths out of each value and key of the parsed document, before it
is written again, so the output stays JSON; for a pattern out of the text around the handles, as it is and as a JSON
string writes it, and a capture that takes part of a secret that went in seals all of it. Output that is empty or only
whitespace holds nothing to seal and comes back as it is, so a command that fails without printing still shows its
`code` and `stderr`. `process.exec`'s options are an object whose `env`, `cwd`, `stdin`, `timeoutMs` and `seal`
are its own and of their type; anything else stops the command before it runs.

A seal fails closed. One the library can't read (a path that isn't in a list, a list of none or more than 64 paths, a
path it can't parse or with more than 128 steps, a labeled value) is a `TypeError`, and so are options it can't see
whole: `fs.read`'s options are an encoding's name or an object whose `encoding`, `secret` and `seal` are its own, not
inherited or a getter. Text
that isn't what a seal needs (JSON for paths, UTF-8 for a pattern, at most 64 MiB, at most 65536 values to seal, a
command's output that wasn't cut at 4 MiB) is an error that says nothing of it, and a file is read no further than
that. None of these ever brings the text in as it is.

## Leaving a part out

`Std::without_parts` keeps every part but the ones named, so an embedder can put its own implementation behind
the same specifier:

```rust
use psychoscript::{Extension, Runtime};
use psychoscript_std::{Host, Part, Std};

/// The embedder's own "std:fs": its own sandbox, its own audit trail, the same names.
struct MyFs;

impl Extension for MyFs {
    fn modules(&self) -> Vec<(String, String)> {
        vec![("std:fs".to_owned(), "myFs".to_owned())]
    }
    // ...and the globals() that gives a run "myFs".
}

let std = Std::without_parts(Host::new("/srv/plugin"), &[Part::Fs])?;
let runtime = Runtime::make()
    .clock(std.clock_provider())
    .extension(std)
    .extension(MyFs);
```

`Std::with_parts` is the same in the other direction: the parts an embedder picks, given in any order, are
deduplicated into the library's own.

## Hashing and signing secrets

`crypto.subtle` works on secrets the program holds as handles. A handle in what it is given (the data, key material,
a signature) is its bytes in the host, and what it makes from a secret is a secret too:

- `importKey` takes a handle as key material, so a key is made from a secret the program never holds. Imported keys
  stay in host memory for the life of one run or session, up to 4096 keys (past that is a `QuotaExceededError`), so
  batch signing should reuse derived keys where possible; using a `CryptoKey` after a suspend/resume or session
  restore fails with `InvalidAccessError`.
- `digest(algorithm, data)` reveals a handle in `data` as its bytes. With `{ name, contentType }` it writes them as
  `fetch` writes them into a body of that type (inside a JSON string of an `application/json` body escaped, in a form
  body form-encoded), so what is hashed is what is sent.
- What is made from a secret comes back as a handle and not as bytes: a digest of data that holds a handle, and a
  signature of such data or with an HMAC key made from one. So the keys of a chain of HMACs (SigV4's signing key)
  never enter the VM, and no more does the hash of a secret. `{ seal: false }` in the algorithm says the program may
  see one, for a digest or a signature that is sent in the clear (a payload's hash, a request's signature);
  `{ seal: true }` keeps anything in the host. An RSA or ECDSA signature of data that holds no handle is public,
  whatever its key: it is what the key is for, and its public half verifies it.

```js
const hmac = { name: "HMAC", hash: "SHA-256" }
let key = await crypto.subtle.importKey("raw", "AWS4" + secretAccessKey, hmac, false, ["sign"])
for (const part of [date, region, service, "aws4_request"]) {
  // Each link is made from the secret, so it is a handle: the signing key never enters the VM.
  key = await crypto.subtle.importKey("raw", await crypto.subtle.sign("HMAC", key, encode(part)), hmac, false, ["sign"])
}
// The payload's hash and the request's signature are sent in the clear: the program says it may see them.
const payload = hex(await crypto.subtle.digest({ name: "SHA-256", contentType, seal: false }, body))
const signature = hex(await crypto.subtle.sign({ name: "HMAC", seal: false }, key, encode(stringToSign)))
```

A `seal` that isn't true or false (`null` too), a `contentType` that isn't a string, and an algorithm that isn't a
name or an object with a string `name` are a `TypeError`, labeled ones too. `sign` and `verify` take only the
algorithm their key was imported for, and anything else is an `InvalidAccessError`.

Sealing by default keeps what a program doesn't mean to see out of it, and out of its state, its output and its
snapshots. A program that means to see a secret can still test guesses at a weak one (a digest it declassifies,
`verify`), as it could before: a handle keeps a secret from landing in the VM, not from the program itself.

## Feature flags

| Feature | Default | What it adds |
| --- | --- | --- |
| `fetch` | yes | `fetch`, `Request`, `Response`, `Blob`, `File`, `FormData`, `AbortController` and streams over HTTP and HTTPS (ureq, rustls, url) |
| `crypto` | yes | `crypto.getRandomValues`, `crypto.randomUUID`, `crypto.subtle` and `crypto.sealedBox`, and the random tag of in-memory secret handles (ring) |
| `compression` | yes | `CompressionStream`, `DecompressionStream` and `zip` (flate2) |

`env`, `fs`, `process` and `time` are always there; without `crypto` a host still gets in-memory secrets, from
the standard library's randomness instead of ring. With `--no-default-features` the crate is `env`, `fs`,
`process` and `time` alone, and `Part::ALL` is those four.

```toml
[dependencies]
psychoscript-std = { version = "0.1", default-features = false, features = ["fetch"] }
```

## Sealed boxes

`crypto.sealedBox(publicKey, message)` seals a message to a 32-byte X25519 public key as libsodium's
`crypto_box_seal` does, and resolves with the box as a `Uint8Array`: only the holder of the private key opens it, with
`crypto_box_seal_open` or any library that opens libsodium's sealed boxes. A handle in the message is its bytes only
on the way into the box, so a secret is sealed to a service's key without entering the VM. GitHub takes the value of an
Actions secret this way:

```js
const { key_id, key } = await (await fetch(`${api}/repos/${repo}/actions/secrets/public-key`, { headers })).json()
const publicKey = Uint8Array.from(atob(key), (c) => c.charCodeAt(0))
const box = await crypto.sealedBox(publicKey, env.get("DEPLOY_TOKEN", { secret: true }))
const encrypted_value = btoa(String.fromCharCode(...box))
await fetch(`${api}/repos/${repo}/actions/secrets/DEPLOY_TOKEN`, { method: "PUT", headers, body: JSON.stringify({ encrypted_value, key_id }) })
```

Each box is made with a key pair of its own, which is dropped once the box is made. A key that isn't 32 bytes, or a
point of small order (whose box anyone could open), is a `DataError`, checked before the message is read. A message
longer than 1 MiB, as given or once its handles are their bytes, is a `QuotaExceededError`. The box is 48 bytes longer than the message, so
its length says the message's. The box is the program's to send where it likes: sealed to a key whose private half
the program holds, a secret is the program's to open.

## License

MIT.
