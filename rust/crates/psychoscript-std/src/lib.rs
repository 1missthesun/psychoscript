#![forbid(unsafe_code)]
//! The psychoscript standard library: what a driver gets from the host.
//!
//! A small, generic library with web-standard shapes, after the WinterTC Minimum Common API where it has one:
//!
//! - fetch, with Request, Response, FormData, Blob, File, AbortController and streams: HTTP and HTTPS with
//!   streaming bodies, and forms as multipart bodies;
//! - crypto: getRandomValues, randomUUID, a subset of crypto.subtle (digest, HMAC, RSA and ECDSA signing) and
//!   libsodium's sealed boxes;
//! - CompressionStream and DecompressionStream, and zip archives;
//! - env.get, fs (read, list, stat, write, remove), process.exec and time (now, sleep), which have no web
//!   standard and stay as small as they can.
//!
//! Nothing in it names a cloud, a wire protocol above HTTP or a credential format. What JavaScript can do, a
//! driver does in JavaScript.
//!
//! It is handle-aware: a secret is a handle in the VM and bytes only here, in the host ([`Secrets`]). Whatever
//! leaves the process (a request, a file, a child's environment) has its handles revealed on the way out, the
//! sources that can bring a secret in can seal it on the way in, and crypto signs with keys the VM never holds.
//!
//! The JavaScript half is a cached boot module: the runtime compiles it once, interprets it once, and clones the
//! VM state it leaves behind into every run. Its host globals are read lazily, when a function that uses one is
//! called, so the boot image never holds a host handle.
//!
//! ```no_run
//! # use psychoscript_std::{Host, Std};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let std = Std::new(Host::new("."))?;
//! let runtime = psychoscript::Runtime::make()
//!     .clock(std.clock_provider())
//!     .extension(std);
//! # Ok(())
//! # }
//! ```
//!
//! An embedder adds one [`Std`] as a [`psychoscript::Extension`], then hands each run the globals it contributes
//! and starts each program with [`Std::BOOT`] when it doesn't use the runtime's boot modules.

#[cfg(feature = "compression")]
mod compress;
mod convert;
#[cfg(feature = "crypto")]
mod crypto;
#[cfg(feature = "fetch")]
mod fetch;
mod fs;
#[cfg(feature = "modules")]
pub mod modules;
mod process;
mod scope;
mod seal;
mod secrets;
mod task;
mod time;
#[cfg(feature = "compression")]
pub mod zip;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use psychoscript::{CompiledModule, HostFunction, HostResult, HostValue, Runtime, Val};
use zeroize::Zeroizing;

#[cfg(feature = "fetch")]
pub use fetch::{DownloadError, download};
pub use scope::{FsScope, HttpScope};
pub use secrets::{
    Encoding, MemorySecrets, Piece, Revealed, SecretError, Secrets, Syntax, encoded,
};
pub use time::Clock;

use convert::{field, flag, object, text};

/// The JavaScript half: the web's classes over the host functions of this crate.
const SOURCE: &str = include_str!("std.js");

/// The compiled library, shared by every [`Std`] in the process. Compiling it is the same work each time, and a
/// failure is the same bug each time.
static LIBRARY_MODULE: OnceLock<Result<CompiledModule, String>> = OnceLock::new();

fn library_module() -> Result<CompiledModule, StdError> {
    LIBRARY_MODULE
        .get_or_init(|| {
            Runtime::make()
                .compile_module(SOURCE, "std:library")
                .map_err(|error| error.message_lossy())
        })
        .clone()
        .map_err(StdError::Source)
}

/// What the library reaches the machine through. The embedder's composition root reads the environment and the
/// clock once and hands them in.
#[derive(Clone)]
pub struct Host {
    /// The machine's environment variables.
    pub env: Arc<BTreeMap<String, String>>,
    pub clock: Clock,
    pub secrets: Arc<dyn Secrets>,
    /// What a relative path of fs and of process.exec is relative to.
    pub cwd: PathBuf,
    /// The User-Agent of a request that doesn't set one.
    pub user_agent: String,
    /// Which paths fs and process.exec may reach.
    pub fs_scope: FsScope,
    /// Which hosts fetch may reach.
    pub http_scope: HttpScope,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            env: Arc::default(),
            clock: Clock::system(),
            secrets: Arc::new(MemorySecrets::new()),
            cwd: PathBuf::from("."),
            user_agent: String::new(),
            fs_scope: FsScope::unrestricted(),
            http_scope: HttpScope::unrestricted(),
        }
    }
}

impl Host {
    /// A host at the given working directory, with the environment empty, the system clock, in-memory secrets
    /// and both scopes unrestricted.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            ..Self::default()
        }
    }

    pub fn with_env(mut self, env: impl Into<Arc<BTreeMap<String, String>>>) -> Self {
        self.env = env.into();
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn Secrets>) -> Self {
        self.secrets = secrets;
        self
    }

    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    pub fn with_fs_scope(mut self, fs_scope: FsScope) -> Self {
        self.fs_scope = fs_scope;
        self
    }

    pub fn with_http_scope(mut self, http_scope: HttpScope) -> Self {
        self.http_scope = http_scope;
        self
    }
}

/// How many parts a build with these features has.
const PART_COUNT: usize = 4
    + cfg!(feature = "fetch") as usize
    + cfg!(feature = "crypto") as usize
    + cfg!(feature = "compression") as usize;

/// A part of the library an embedder can leave out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// fetch, Request and Response.
    #[cfg(feature = "fetch")]
    Fetch,
    /// crypto.
    ///
    /// `crypto.sealedBox` seals a message, secrets in it too, to any public key the program gives it, and the box is
    /// the program's to send where it likes: a secret sealed to a key whose private half the program holds is the
    /// program's to open. An embedder whose programs must not see a secret leaves this part out, or gives them no
    /// handle of it.
    #[cfg(feature = "crypto")]
    Crypto,
    /// env.
    Env,
    /// fs.
    Fs,
    /// process.
    Process,
    /// time.
    Time,
    /// CompressionStream, DecompressionStream and zip.
    #[cfg(feature = "compression")]
    Compression,
}

impl Part {
    /// Every part this build has, in the order the library names them.
    ///
    /// It is an array and not a slice so that `&Part::ALL` coerces to `&[Part]` under every feature combination.
    pub const ALL: [Part; PART_COUNT] = [
        #[cfg(feature = "fetch")]
        Part::Fetch,
        #[cfg(feature = "crypto")]
        Part::Crypto,
        Part::Env,
        Part::Fs,
        Part::Process,
        Part::Time,
        #[cfg(feature = "compression")]
        Part::Compression,
    ];

    fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "fetch")]
            Part::Fetch => "fetch",
            #[cfg(feature = "crypto")]
            Part::Crypto => "crypto",
            Part::Env => "env",
            Part::Fs => "fs",
            Part::Process => "process",
            Part::Time => "time",
            #[cfg(feature = "compression")]
            Part::Compression => "compression",
        }
    }

    /// The module specifier a part answers to, and the global it is.
    fn module_alias(self) -> (&'static str, &'static str) {
        match self {
            #[cfg(feature = "fetch")]
            Part::Fetch => ("std:fetch", "fetch"),
            #[cfg(feature = "crypto")]
            Part::Crypto => ("std:crypto", "crypto"),
            Part::Env => ("std:env", "env"),
            Part::Fs => ("std:fs", "fs"),
            Part::Process => ("std:process", "process"),
            Part::Time => ("std:time", "time"),
            #[cfg(feature = "compression")]
            Part::Compression => ("std:zip", "zip"),
        }
    }
}

/// The library could not be set up.
#[derive(Debug, thiserror::Error)]
pub enum StdError {
    /// The JavaScript half doesn't compile: a bug in this crate.
    #[error("the standard library's JavaScript doesn't compile: {0}")]
    Source(String),
}

/// The standard library, ready to be handed to runs.
#[derive(Clone)]
pub struct Std {
    host: Host,
    parts: Vec<Part>,
    #[cfg(feature = "fetch")]
    agent: ureq::Agent,
    /// The boot module that binds `__std_parts` before the library reads it.
    parts_module: CompiledModule,
    /// The boot module that is the library itself.
    module: CompiledModule,
    scope: String,
}

impl Std {
    /// The statement a program starts with: it installs the library's globals.
    pub const BOOT: &'static str = "__std_boot();";

    /// The whole library.
    pub fn new(host: Host) -> Result<Self, StdError> {
        Self::with_parts(host, &Part::ALL)
    }

    /// The parts an embedder picks. The streams and AbortController come with any of them.
    ///
    /// The parts are deduplicated and put in [`Part::ALL`] order, so two lists of the same parts make the same
    /// library and the same scope.
    pub fn with_parts(host: Host, parts: &[Part]) -> Result<Self, StdError> {
        let parts: Vec<Part> = Part::ALL
            .into_iter()
            .filter(|part| parts.contains(part))
            .collect();
        let module = library_module()?;
        let part_names: Vec<&'static str> = parts.iter().map(|part| part.name()).collect();
        let names = serde_json::to_string(&part_names)
            .map_err(|error| StdError::Source(error.to_string()))?;
        let parts_module = Runtime::make()
            .compile_module(&format!("({{ __std_parts: {names} }});"), "std:parts")
            .map_err(|error| StdError::Source(error.message_lossy()))?;
        let scope = scope::scope_digest(
            &part_names,
            &host.fs_scope,
            &host.http_scope,
            host.env.keys(),
            &host.cwd,
        );
        #[cfg(feature = "fetch")]
        let agent = fetch::agent(&host.user_agent, &host.env, &host.http_scope);
        Ok(Self {
            host,
            parts,
            #[cfg(feature = "fetch")]
            agent,
            parts_module,
            module,
            scope,
        })
    }

    /// The library without the parts an embedder leaves out.
    pub fn without_parts(host: Host, omit: &[Part]) -> Result<Self, StdError> {
        let kept: Vec<Part> = Part::ALL
            .into_iter()
            .filter(|part| !omit.contains(part))
            .collect();
        Self::with_parts(host, &kept)
    }

    /// The clock [`Runtime::clock`](psychoscript::Runtime::clock) takes, so that `Date.now` and the library's
    /// own `time` agree.
    pub fn clock_provider(&self) -> Clock {
        self.host.clock.clone()
    }

    pub fn host(&self) -> &Host {
        &self.host
    }

    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// The `__std` object: which parts this build has, and each one's host functions. Every access to one is
    /// lazy, from a function the boot image installed, so none of these values outlives its run.
    fn native_namespace(&self) -> HostValue {
        let host = &self.host;
        let mut native = vec![(
            "parts",
            HostValue::array(self.parts.iter().map(|part| HostValue::from(part.name()))),
        )];
        for part in &self.parts {
            match part {
                #[cfg(feature = "fetch")]
                Part::Fetch => native.push((
                    "fetch",
                    fetch::namespace(&self.agent, &host.secrets, &host.http_scope),
                )),
                #[cfg(feature = "crypto")]
                Part::Crypto => native.push(("crypto", crypto::namespace(&host.secrets))),
                Part::Env => native.push(("env", env(host))),
                Part::Fs => native.push((
                    "fs",
                    fs::namespace(&host.cwd, &host.secrets, &host.fs_scope),
                )),
                Part::Process => native.push((
                    "process",
                    process::namespace(&host.cwd, &host.secrets, &host.fs_scope),
                )),
                Part::Time => native.push(("time", time::namespace(&host.clock))),
                #[cfg(feature = "compression")]
                Part::Compression => {
                    native.push(("compress", compress::namespace()));
                    native.push(("zip", zip::namespace()));
                }
            }
        }
        // The sleep behind AbortSignal.timeout, whether or not the program gets "time".
        native.push(("clock", time::namespace(&host.clock)));
        HostValue::object(native)
    }

    /// The host globals of one run, without the runtime's boot modules: `__std` and the `__std_boot` that
    /// evaluates the library and installs what it returns. What a run opens (keys, requests, compression
    /// streams) lives in them and goes when the run does.
    pub fn globals(&self) -> Vec<(String, HostValue)> {
        let module = self.module.clone();
        let boot = HostFunction::direct(move |ctx, _| {
            let exports = ctx.eval_compiled(&module)?;
            for key in ctx.keys(exports) {
                let Some(name) = ctx.text(key).map(|name| name.into_owned()) else {
                    continue;
                };
                let value = ctx.get(exports, &name)?;
                ctx.set_global(&name, value)?;
            }
            Ok(Val::undefined())
        });
        vec![
            ("__std".to_owned(), self.native_namespace()),
            ("__std_boot".to_owned(), HostValue::from(boot)),
        ]
    }
}

impl psychoscript::Extension for Std {
    /// `__std` alone: the library's own globals come from the cached boot modules, not from each run.
    fn globals(&self, _run: &psychoscript::Run) -> Vec<(String, HostValue)> {
        vec![("__std".to_owned(), self.native_namespace())]
    }

    fn modules(&self) -> Vec<(String, String)> {
        self.parts
            .iter()
            .map(|part| {
                let (specifier, global) = part.module_alias();
                (specifier.to_owned(), global.to_owned())
            })
            .collect()
    }

    fn boot_modules(&self) -> Vec<CompiledModule> {
        vec![self.parts_module.clone(), self.module.clone()]
    }

    fn scope_id(&self) -> Option<String> {
        Some(self.scope.clone())
    }
}

/// env.get: one environment variable, as text or, when asked, as a handle.
fn env(host: &Host) -> HostValue {
    let (variables, secrets) = (host.env.clone(), host.secrets.clone());
    let get = HostFunction::new(move |args, _| -> HostResult {
        let name = text(args.first()).unwrap_or_default();
        let Some(value) = variables.get(&name) else {
            return Ok(HostValue::Undefined);
        };
        if flag(field(args.get(1), "secret")) {
            return Ok(HostValue::from(
                secrets.seal(Zeroizing::new(value.clone().into_bytes())),
            ));
        }
        Ok(HostValue::from(value.clone()))
    });
    object([("get", HostValue::from(get))])
}
