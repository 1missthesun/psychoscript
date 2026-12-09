//! What a run may reach: the file system roots its fs is confined to, the hosts its fetch may reach, and the
//! digest that pins all of it (with the library's parts, its environment and its working directory) into the
//! snapshot's host identity.
//!
//! A scope is the embedder's policy, not a sandbox of the process: it says what the standard library offers a
//! run, so a host can give a plugin a directory and a handful of hosts instead of the machine.

use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};

/// Which paths a run's fs may reach.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FsScope {
    /// Every path the process can reach.
    #[default]
    Unrestricted,
    /// Only the paths under these roots, with symbolic links that lead out of them refused.
    Roots(Vec<PathBuf>),
}

impl FsScope {
    /// Every path the process can reach.
    pub fn unrestricted() -> Self {
        FsScope::Unrestricted
    }

    /// Only the paths under "roots".
    pub fn roots(roots: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
        FsScope::Roots(roots.into_iter().map(Into::into).collect())
    }

    /// Whether a path is checked at all.
    pub(crate) fn is_restricted(&self) -> bool {
        matches!(self, FsScope::Roots(_))
    }

    /// The permission bits a run may set: only the three lowest groups of a restricted scope, so a run under roots
    /// can't hand a file to every user of the machine.
    pub(crate) fn mask_mode(&self, mode: u32) -> u32 {
        match self {
            FsScope::Unrestricted => mode,
            FsScope::Roots(_) => mode & 0o777,
        }
    }

    /// The path of a file a run reads.
    pub(crate) fn resolve_read(&self, cwd: &Path, raw: &str) -> Result<PathBuf, std::io::Error> {
        self.resolve(Reach::Read, cwd, raw)
    }

    /// The path of a file a run writes or creates.
    pub(crate) fn resolve_write(&self, cwd: &Path, raw: &str) -> Result<PathBuf, std::io::Error> {
        self.resolve(Reach::Write, cwd, raw)
    }

    /// The path of an entry a run stats: a file, a directory or a symbolic link.
    pub(crate) fn resolve_stat(&self, cwd: &Path, raw: &str) -> Result<PathBuf, std::io::Error> {
        self.resolve(Reach::Stat, cwd, raw)
    }

    /// The path of an entry a run removes. The entry itself may be a link of any target: what is removed is the
    /// link.
    pub(crate) fn resolve_remove(&self, cwd: &Path, raw: &str) -> Result<PathBuf, std::io::Error> {
        self.resolve(Reach::Remove, cwd, raw)
    }

    /// The path of a directory a run lists or makes.
    pub(crate) fn resolve_dir(&self, cwd: &Path, raw: &str) -> Result<PathBuf, std::io::Error> {
        self.resolve(Reach::Dir, cwd, raw)
    }

    fn resolve(&self, reach: Reach, cwd: &Path, raw: &str) -> Result<PathBuf, std::io::Error> {
        let FsScope::Roots(roots) = self else {
            return Ok(cwd.join(raw));
        };
        if raw.as_bytes().contains(&0) || roots.is_empty() {
            return Err(denied(raw));
        }
        let roots: Vec<PathBuf> = roots
            .iter()
            .filter_map(|root| canonicalize_loose(root))
            .collect();
        if roots.is_empty() {
            return Err(denied(raw));
        }
        let base = if cwd.is_absolute() {
            cwd.to_path_buf()
        } else {
            std::env::current_dir().map_err(|_| denied(raw))?.join(cwd)
        };
        let candidate = normalize(&base.join(raw));
        if matches!(reach, Reach::Remove) {
            // What a run removes is the entry, never what it points at: the parent has to be inside, and the entry
            // itself not a root, which a run would otherwise take away.
            let parent = candidate.parent().ok_or_else(|| denied(raw))?;
            verify(parent, &roots, raw)?;
            if canonicalize_loose(&candidate).is_some_and(|target| roots.contains(&target)) {
                return Err(denied(raw));
            }
            return Ok(candidate);
        }
        let resolved = verify(&candidate, &roots, raw)?;
        if matches!(reach, Reach::Write) && roots.contains(&resolved) {
            return Err(denied(raw));
        }
        Ok(candidate)
    }
}

/// What a run does with the path it resolves.
#[derive(Clone, Copy)]
enum Reach {
    Read,
    Write,
    Stat,
    Remove,
    Dir,
}

/// Maximum number of symbolic link indirections followed while checking a path (matches POSIX SYMLOOP_MAX).
const MAX_SYMLINK_HOPS: usize = 40;

/// Checks that "path" resolves inside one of the canonical roots, following every symbolic link on the way
/// (including chains of dangling links) up to `MAX_SYMLINK_HOPS` and requiring the final destination to stay
/// inside: what a link points at is what the run reaches.
fn verify(path: &Path, roots: &[PathBuf], raw: &str) -> Result<PathBuf, std::io::Error> {
    let resolved = resolve_following_links(path, 0).ok_or_else(|| denied(raw))?;
    // The path every link on the way leads to is what the run reaches: a root that has not been made yet has
    // ancestors outside itself, so only the end of the walk is held to the roots.
    if !under_any(roots, &resolved) {
        return Err(denied(raw));
    }
    Ok(resolved)
}

/// Resolves `path` canonically even when the final segments do not exist yet, following every symbolic link
/// encountered along the way (including chained dangling links) up to `MAX_SYMLINK_HOPS`.
fn resolve_following_links(path: &Path, depth: usize) -> Option<PathBuf> {
    if depth > MAX_SYMLINK_HOPS {
        return None;
    }
    let (existing, rest) = existing_ancestor(path);
    let mut resolved = if existing.as_os_str().is_empty() {
        std::env::current_dir().ok()?
    } else {
        existing.canonicalize().ok()?
    };
    for (index, segment) in rest.iter().enumerate() {
        resolved.push(segment);
        if let Ok(metadata) = resolved.symlink_metadata()
            && metadata.file_type().is_symlink()
        {
            let target = std::fs::read_link(&resolved).ok()?;
            let mut next = if target.is_absolute() {
                target
            } else {
                resolved
                    .parent()
                    .unwrap_or_else(|| Path::new("/"))
                    .join(target)
            };
            for remaining in &rest[index + 1..] {
                next.push(remaining);
            }
            return resolve_following_links(&normalize(&next), depth + 1);
        }
    }
    Some(resolved)
}

fn denied(raw: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!("{raw}: outside the run's file system scope"),
    )
}

fn under_any(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

/// Removes the "." and ".." of a path without touching the file system, so a path can be compared before its
/// ancestors are resolved.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::ParentDir) => out.push(".."),
                // A root has no parent.
                Some(_) => {}
                None => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The deepest ancestor of "path" that exists, and the segments below it that do not (in order).
///
/// "exists" follows links, so a dangling link is part of what does not exist: the walk stops at its parent.
fn existing_ancestor(path: &Path) -> (PathBuf, Vec<OsString>) {
    let mut rest: Vec<OsString> = Vec::new();
    let mut current = path.to_path_buf();
    while !current.exists() {
        let Some(name) = current.file_name().map(|name| name.to_owned()) else {
            break;
        };
        let Some(parent) = current.parent() else {
            break;
        };
        rest.push(name);
        current = parent.to_path_buf();
        if current.as_os_str().is_empty() {
            break;
        }
    }
    rest.reverse();
    (current, rest)
}

/// The canonical path of "path", or of the deepest existing ancestor with the segments that do not exist yet
/// re-attached: a root that has not been made yet still scopes what would land under it.
pub(crate) fn canonicalize_loose(path: &Path) -> Option<PathBuf> {
    let (existing, rest) = existing_ancestor(path);
    let mut resolved = if existing.as_os_str().is_empty() {
        std::env::current_dir().ok()?
    } else {
        existing.canonicalize().ok()?
    };
    for segment in rest {
        resolved.push(segment);
    }
    Some(resolved)
}

/// Which hosts a run's fetch may reach.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HttpScope {
    /// Every host the machine can reach.
    #[default]
    Unrestricted,
    /// The hosts an embedder names, and, unless told otherwise, no private or reserved address.
    Scoped {
        /// The hosts, as written for a match: a name ("api.example.com") or a wildcard ("*.example.com").
        allowed_hosts: Vec<String>,
        /// Whether addresses that are loopback, private, link-local or otherwise reserved (and the metadata
        /// services that live on them) are refused.
        deny_private_ips: bool,
    },
}

#[cfg_attr(
    not(feature = "fetch"),
    allow(dead_code, reason = "these checks run where fetch does")
)]
impl HttpScope {
    /// Every host the machine can reach.
    pub fn unrestricted() -> Self {
        HttpScope::Unrestricted
    }

    /// Denies private and reserved addresses by default; add hosts with `allow_host` or `allow_hosts` to
    /// restrict to an allowlist (when empty, any non-private host is permitted).
    pub fn scoped() -> Self {
        HttpScope::Scoped {
            allowed_hosts: Vec::new(),
            deny_private_ips: true,
        }
    }

    /// Adds a host: a name ("api.example.com") or a wildcard ("*.example.com", which admits every name below
    /// "example.com" but neither "example.com" itself nor a name that only ends the same way, as "evil-example.com"
    /// does).
    pub fn allow_host(self, host: impl Into<String>) -> Self {
        let mut scope = self;
        if let HttpScope::Scoped { allowed_hosts, .. } = &mut scope {
            let host = normalize_host(&host.into());
            if !host.is_empty() && !allowed_hosts.contains(&host) {
                allowed_hosts.push(host);
            }
        }
        scope
    }

    /// Adds hosts, as "allow_host" does.
    pub fn allow_hosts(self, hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
        hosts
            .into_iter()
            .fold(self, |scope, host| scope.allow_host(host))
    }

    /// Whether private and reserved addresses are refused.
    pub fn deny_private_ips(self, deny: bool) -> Self {
        let mut scope = self;
        if let HttpScope::Scoped {
            deny_private_ips, ..
        } = &mut scope
        {
            *deny_private_ips = deny;
        }
        scope
    }

    /// Whether a host is checked at all.
    pub(crate) fn is_restricted(&self) -> bool {
        matches!(self, HttpScope::Scoped { .. })
    }

    /// Checks a host as a request names it, before anything is looked up: a name against the allowed hosts, an
    /// address against the refusals of "check_ip".
    pub(crate) fn check_host(&self, host: &str) -> Result<(), String> {
        let HttpScope::Scoped { allowed_hosts, .. } = self else {
            return Ok(());
        };
        let host = normalize_host(host);
        if host.is_empty() {
            return Err("a request to no host is not allowed".to_owned());
        }
        if !allowed_hosts.is_empty()
            && !allowed_hosts
                .iter()
                .any(|allowed| host_is_allowed(allowed, &host))
        {
            return Err(format!("{host}: not one of the run's allowed hosts"));
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            self.check_ip(ip)?;
        }
        Ok(())
    }

    /// Checks an address the name resolved to, or a request made to the address itself: under "deny_private_ips",
    /// loopback, private, link-local, multicast, reserved and documentation addresses are refused, wherever an
    /// IPv4 address hides inside an IPv6 one.
    pub(crate) fn check_ip(&self, ip: IpAddr) -> Result<(), String> {
        let HttpScope::Scoped {
            deny_private_ips: true,
            ..
        } = self
        else {
            return Ok(());
        };
        let blocked = match ip {
            IpAddr::V4(v4) => private_v4(v4),
            IpAddr::V6(v6) => private_v6(v6),
        };
        if blocked {
            Err(format!(
                "{ip}: a private or reserved address, which this run may not reach"
            ))
        } else {
            Ok(())
        }
    }
}

/// A host as compared: lower case, no brackets around an IPv6 address and no trailing dot of a fully qualified
/// name.
fn normalize_host(host: &str) -> String {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    let host = host.to_ascii_lowercase();
    host.strip_suffix('.').unwrap_or(&host).to_owned()
}

#[cfg_attr(
    not(feature = "fetch"),
    allow(dead_code, reason = "these checks run where fetch does")
)]
fn host_is_allowed(allowed: &str, host: &str) -> bool {
    match allowed.strip_prefix("*.") {
        Some(suffix) => {
            !suffix.is_empty()
                && host.len() > suffix.len() + 1
                && host.ends_with(suffix)
                && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
        }
        None => allowed == host,
    }
}

#[cfg_attr(
    not(feature = "fetch"),
    allow(dead_code, reason = "these checks run where fetch does")
)]
fn v4_of(high: u16, low: u16) -> Ipv4Addr {
    let [high_high, high_low] = high.to_be_bytes();
    let [low_high, low_low] = low.to_be_bytes();
    Ipv4Addr::new(high_high, high_low, low_high, low_low)
}

/// Whether an IPv4 address is one a run may not reach: unspecified, loopback, the private blocks, link-local
/// (where the clouds' metadata services answer), carrier-grade NAT (where Alibaba's answers), IETF and
/// documentation ranges, and multicast or reserved space.
#[cfg_attr(
    not(feature = "fetch"),
    allow(dead_code, reason = "these checks run where fetch does")
)]
fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0
        || a == 127
        || a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224
}

/// Whether an IPv6 address is one a run may not reach, including one that carries an IPv4 address it may not
/// reach: mapped, NAT64 and 6to4.
#[cfg_attr(
    not(feature = "fetch"),
    allow(dead_code, reason = "these checks run where fetch does")
)]
fn private_v6(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return private_v4(mapped);
    }
    let segments = ip.segments();
    // ULA (fc00::/7), link-local (fe80::/10), deprecated site-local (fec0::/10), multicast (ff00::/8).
    if segments[0] & 0xfe00 == 0xfc00
        || segments[0] & 0xffc0 == 0xfe80
        || segments[0] & 0xffc0 == 0xfec0
        || segments[0] & 0xff00 == 0xff00
    {
        return true;
    }
    // Documentation (2001:db8::/32), Teredo (2001::/32), and RFC 6666 discard-only (100::/64).
    if (segments[0] == 0x2001 && (segments[1] == 0x0db8 || segments[1] == 0))
        || (segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0)
    {
        return true;
    }
    // Deprecated IPv4-compatible IPv6 (::a.b.c.d) and RFC 2765 IPv4-translated (::ffff:0:a.b.c.d).
    if segments[0..6] == [0, 0, 0, 0, 0, 0] || segments[0..6] == [0, 0, 0, 0, 0xffff, 0] {
        return private_v4(v4_of(segments[6], segments[7]));
    }
    // NAT64: RFC 6052 well-known prefix (64:ff9b::/96) checks embedded IPv4; RFC 8215 local-use (64:ff9b:1::/48) is always local.
    if segments[0] == 0x0064 && segments[1] == 0xff9b {
        if segments[2] == 1 {
            return true;
        }
        if segments[2] == 0 && segments[3] == 0 && segments[4] == 0 && segments[5] == 0 {
            return private_v4(v4_of(segments[6], segments[7]));
        }
    }
    // 6to4 (2002::/16) embeds an IPv4 address in segments 1..=2.
    if segments[0] == 0x2002 {
        return private_v4(v4_of(segments[1], segments[2]));
    }
    false
}

/// A deterministic 128-bit digest of everything a run's host identity is made of: the library's parts, the two
/// scopes, the environment names it can read and the working directory its paths are relative to.
///
/// Two independent 64-bit FNV-1a lanes over length-prefixed fields: the same inputs always give the same text, and
/// two different inputs of the same total length do not collide by juxtaposition. The result goes into a
/// snapshot's host identity, so a state restored where any of it differs is not taken for the same host.
pub(crate) fn scope_digest(
    parts: &[&str],
    fs_scope: &FsScope,
    http_scope: &HttpScope,
    env_keys: impl Iterator<Item = impl AsRef<str>>,
    cwd: &Path,
) -> String {
    let mut digest = Digest::new();
    digest.count(parts.len());
    for part in parts {
        digest.text(part);
    }
    match fs_scope {
        FsScope::Unrestricted => digest.text("fs:unrestricted"),
        FsScope::Roots(roots) => {
            digest.text("fs:roots");
            let mut roots: Vec<String> = roots
                .iter()
                .map(|root| {
                    canonicalize_loose(root)
                        .unwrap_or_else(|| normalize(root))
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            roots.sort();
            digest.count(roots.len());
            for root in &roots {
                digest.text(root);
            }
        }
    }
    match http_scope {
        HttpScope::Unrestricted => digest.text("http:unrestricted"),
        HttpScope::Scoped {
            allowed_hosts,
            deny_private_ips,
        } => {
            digest.text("http:scoped");
            digest.bytes(&[u8::from(*deny_private_ips)]);
            let mut hosts = allowed_hosts.clone();
            hosts.sort();
            digest.count(hosts.len());
            for host in &hosts {
                digest.text(host);
            }
        }
    }
    let mut keys: Vec<String> = env_keys.map(|key| key.as_ref().to_owned()).collect();
    keys.sort();
    digest.count(keys.len());
    for key in &keys {
        digest.text(key);
    }
    let cwd = canonicalize_loose(cwd).unwrap_or_else(|| cwd.to_path_buf());
    digest.text(&cwd.to_string_lossy());
    digest.finish()
}

/// Two FNV-1a lanes with their own offsets and primes.
pub(crate) struct Digest {
    first: u64,
    second: u64,
}

const FIRST_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FIRST_PRIME: u64 = 0x0000_0100_0000_01b3;
const SECOND_OFFSET: u64 = 0x8422_2325_cbf2_9ce4;
const SECOND_PRIME: u64 = 0x9e37_79b9_7f4a_7c15;

impl Digest {
    pub(crate) fn new() -> Self {
        Self {
            first: FIRST_OFFSET,
            second: SECOND_OFFSET,
        }
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.first = (self.first ^ u64::from(byte)).wrapping_mul(FIRST_PRIME);
            self.second = (self.second ^ u64::from(byte)).wrapping_mul(SECOND_PRIME);
        }
    }

    pub(crate) fn count(&mut self, count: usize) {
        self.bytes(&(count as u64).to_le_bytes());
    }

    pub(crate) fn text(&mut self, text: &str) {
        self.count(text.len());
        self.bytes(text.as_bytes());
    }

    #[cfg(feature = "modules")]
    pub(crate) fn finish_with(&self, prefix: &str) -> String {
        format!("{prefix}:{:016x}{:016x}", self.first, self.second)
    }

    fn finish(&self) -> String {
        format!(
            "psychoscript-std:v1:{:016x}{:016x}",
            self.first, self.second
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A directory of its own per test, under the system's temporary one, removed when the test is done.
    struct Scratch(PathBuf);

    static DIRS: AtomicU64 = AtomicU64::new(0);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "psychoscript-std-scope-{tag}-{}-{}",
                std::process::id(),
                DIRS.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unrestricted_is_the_default_and_changes_nothing() {
        let scope = FsScope::default();
        assert!(!scope.is_restricted());
        assert_eq!(FsScope::unrestricted(), scope);
        assert_eq!(scope.mask_mode(0o4755), 0o4755);
        assert_eq!(
            scope
                .resolve_read(Path::new("/work"), "/etc/passwd")
                .unwrap(),
            Path::new("/etc/passwd")
        );
        assert_eq!(
            scope.resolve_write(Path::new("/work"), "a/b.txt").unwrap(),
            Path::new("/work/a/b.txt")
        );
        assert!(HttpScope::default().check_host("127.0.0.1").is_ok());
        assert!(HttpScope::default().check_host("").is_ok());
        assert!(!HttpScope::default().is_restricted());
    }

    #[test]
    fn roots_admit_what_is_under_them_and_refuse_the_rest() {
        let scratch = Scratch::new("roots");
        let root = scratch.join("root");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(root.join("file.txt"), b"hello").unwrap();
        let scope = FsScope::roots([root.clone()]);

        assert!(scope.is_restricted());
        assert_eq!(scope.mask_mode(0o4755), 0o755);
        assert_eq!(
            scope.resolve_read(&root, "file.txt").unwrap(),
            root.join("file.txt")
        );
        assert!(scope.resolve_read(&root, "nested").is_ok());
        assert!(scope.resolve_read(&root, "nested/missing.txt").is_ok());
        assert!(scope.resolve_write(&root, "nested/new.txt").is_ok());
        assert!(scope.resolve_stat(&root, "file.txt").is_ok());
        assert!(scope.resolve_dir(&root, "nested").is_ok());
        assert!(scope.resolve_remove(&root, "file.txt").is_ok());
        assert!(scope.resolve_dir(&root, "made/later").is_ok());

        for raw in [
            "../escape",
            "../../escape",
            "nested/../../escape",
            "/etc/passwd",
        ] {
            assert_eq!(
                scope.resolve_read(&root, raw).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied,
                "{raw}"
            );
            assert_eq!(
                scope.resolve_write(&root, raw).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied,
                "{raw}"
            );
        }
    }

    #[test]
    fn a_relative_path_is_relative_to_the_working_directory() {
        let scratch = Scratch::new("cwd");
        let root = scratch.join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let scope = FsScope::roots([root.clone()]);
        assert_eq!(
            scope
                .resolve_read(&root.join("sub"), "../file.txt")
                .unwrap(),
            root.join("file.txt")
        );
        assert!(
            scope
                .resolve_read(&root.join("sub"), "../../escape")
                .is_err()
        );
    }

    #[test]
    fn a_nul_byte_is_refused() {
        let scope = FsScope::roots([std::env::temp_dir()]);
        for raw in ["a\u{0}b", "\u{0}"] {
            assert_eq!(
                scope.resolve_read(Path::new("/"), raw).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn no_roots_refuse_every_path() {
        let scope = FsScope::roots(Vec::<PathBuf>::new());
        assert!(scope.is_restricted());
        for raw in ["/", ".", "file.txt"] {
            assert_eq!(
                scope.resolve_dir(Path::new("/"), raw).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied,
                "{raw}"
            );
        }
    }

    #[test]
    fn a_root_that_does_not_exist_yet_still_scopes() {
        let scratch = Scratch::new("future");
        let root = scratch.join("future/root");
        let scope = FsScope::roots([root.clone()]);
        assert!(scope.resolve_write(&root, "a.txt").is_ok());
        assert!(scope.resolve_dir(&root, "deeper").is_ok());
        assert!(scope.resolve_write(&root, "../a.txt").is_err());
        assert!(scope.resolve_write(&root, "../../a.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_root_named_through_a_link_scopes_its_real_directory() {
        let scratch = Scratch::new("root-link");
        let real = scratch.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = scratch.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::fs::write(real.join("file.txt"), b"x").unwrap();
        let scope = FsScope::roots([link]);
        assert!(scope.resolve_read(&real, "file.txt").is_ok());
        assert!(scope.resolve_write(&real, "new.txt").is_ok());
        assert!(scope.resolve_read(&real, "../escape").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_lead_out_of_a_root() {
        use std::os::unix::fs::symlink;

        let scratch = Scratch::new("links");
        let root = scratch.join("root");
        let outside = scratch.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"s").unwrap();
        std::fs::write(root.join("own.txt"), b"o").unwrap();
        symlink(&outside, root.join("door")).unwrap();
        symlink(outside.join("secret"), root.join("secret-link")).unwrap();
        symlink(outside.join("missing"), root.join("dangling")).unwrap();
        symlink(root.join("dangling"), root.join("chained-dangling")).unwrap();
        symlink(root.join("loop-b"), root.join("loop-a")).unwrap();
        symlink(root.join("loop-a"), root.join("loop-b")).unwrap();
        symlink(root.join("own.txt"), root.join("inside-link")).unwrap();

        let scope = FsScope::roots([root.clone()]);
        // A link out of the root takes nothing with it (including chained dangling links and loops).
        assert!(scope.resolve_read(&root, "door/secret").is_err());
        assert!(scope.resolve_read(&root, "secret-link").is_err());
        assert!(scope.resolve_stat(&root, "secret-link").is_err());
        assert!(scope.resolve_dir(&root, "door").is_err());
        assert!(scope.resolve_write(&root, "door/new").is_err());
        assert!(scope.resolve_write(&root, "dangling").is_err());
        assert!(scope.resolve_read(&root, "dangling").is_err());
        assert!(scope.resolve_write(&root, "chained-dangling").is_err());
        assert!(scope.resolve_read(&root, "chained-dangling").is_err());
        assert!(scope.resolve_read(&root, "loop-a").is_err());
        // A link that stays inside is followed.
        assert!(scope.resolve_read(&root, "inside-link").is_ok());
        assert!(scope.resolve_write(&root, "inside-link").is_ok());
        // Removing the entry removes the link itself, wherever it points; removing through a link leaves the
        // root.
        assert!(scope.resolve_remove(&root, "dangling").is_ok());
        assert!(scope.resolve_remove(&root, "secret-link").is_ok());
        assert!(scope.resolve_remove(&root, "door/secret").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_root_itself_is_not_removed() {
        let scratch = Scratch::new("keep-root");
        let root = scratch.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let scope = FsScope::roots([root.clone()]);
        assert_eq!(
            scope.resolve_remove(&root, ".").unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(scope.resolve_remove(&root, "file.txt").is_ok());
    }

    #[test]
    fn scoped_hosts_admit_exact_names_and_wildcards() {
        let scope = HttpScope::scoped().allow_hosts(["API.Example.com.", "*.trusted.test"]);
        assert!(scope.is_restricted());
        assert!(scope.check_host("api.example.com").is_ok());
        assert!(scope.check_host("API.EXAMPLE.COM.").is_ok());
        assert!(scope.check_host("a.trusted.test").is_ok());
        assert!(scope.check_host("deep.a.trusted.test").is_ok());
        assert!(scope.check_host("trusted.test").is_err());
        assert!(scope.check_host("evil-trusted.test").is_err());
        assert!(scope.check_host("x.evil-trusted.test").is_err());
        assert!(scope.check_host("other.test").is_err());
        assert!(scope.check_host("").is_err());
        assert!(scope.check_host("   ").is_err());
        // No host list at all admits every public name, and refuses the machine's own addresses.
        let open = HttpScope::scoped();
        assert!(open.check_host("example.com").is_ok());
        assert!(open.check_host("localhost").is_ok());
        assert!(open.check_host("127.0.0.1").is_err());
        assert!(open.check_host("[::1]").is_err());
    }

    #[test]
    fn private_and_reserved_addresses_are_refused() {
        let scope = HttpScope::scoped();
        let blocked = [
            "0.0.0.0",
            "127.0.0.1",
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "192.0.0.192",
            "192.0.2.5",
            "198.18.0.1",
            "198.51.100.5",
            "203.0.113.5",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fd00:ec2::254",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a00:1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::a00:1",
            "64:ff9b:1::101:101",
            "100::1",
            "fec0::1",
            "::127.0.0.1",
            "2002:0a00:0001::",
            "2002:7f00:0001::",
        ];
        for address in blocked {
            let ip: IpAddr = address.parse().unwrap();
            assert!(scope.check_ip(ip).is_err(), "{address}");
        }
        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "172.15.0.1",
            "172.32.0.1",
            "192.169.0.1",
            "100.63.0.1",
            "100.128.0.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
            "2002:0101:0101::",
        ];
        for address in allowed {
            let ip: IpAddr = address.parse().unwrap();
            assert!(scope.check_ip(ip).is_ok(), "{address}");
        }
        // A private network can want its own addresses.
        let open = HttpScope::scoped()
            .deny_private_ips(false)
            .allow_host("localhost");
        assert!(open.check_ip("127.0.0.1".parse().unwrap()).is_ok());
        assert!(open.check_host("localhost").is_ok());
        assert!(open.check_host("example.com").is_err());
        assert!(open.check_ip("10.0.0.1".parse().unwrap()).is_ok());
        assert!(
            HttpScope::scoped()
                .deny_private_ips(false)
                .check_host("10.0.0.1")
                .is_ok()
        );
    }

    #[test]
    fn the_digest_separates_fields_that_would_join_differently() {
        let fs = FsScope::default();
        let http = HttpScope::default();
        let cwd = Path::new("/work");
        let one = scope_digest(&["ab", "c"], &fs, &http, ["A"].into_iter(), cwd);
        let two = scope_digest(&["a", "bc"], &fs, &http, ["A"].into_iter(), cwd);
        assert_ne!(one, two);
        assert_ne!(
            one,
            scope_digest(&["ab", "c"], &fs, &http, ["A", "B"].into_iter(), cwd)
        );
        assert_eq!(
            one,
            scope_digest(&["ab", "c"], &fs, &http, ["A"].into_iter(), cwd)
        );
        assert!(one.starts_with("psychoscript-std:v1:"));
        assert_eq!(one.len(), "psychoscript-std:v1:".len() + 32);
        assert_eq!(one, one.to_ascii_lowercase());
    }

    #[test]
    fn the_digest_tells_every_part_of_a_host_apart() {
        let cwd = Path::new("/work");
        let base = scope_digest(
            &["fetch", "fs"],
            &FsScope::default(),
            &HttpScope::default(),
            ["HOME"].into_iter(),
            cwd,
        );
        assert_ne!(
            base,
            scope_digest(
                &["fetch"],
                &FsScope::default(),
                &HttpScope::default(),
                ["HOME"].into_iter(),
                cwd
            )
        );
        assert_ne!(
            base,
            scope_digest(
                &["fetch", "fs"],
                &FsScope::roots(["/srv"]),
                &HttpScope::default(),
                ["HOME"].into_iter(),
                cwd
            )
        );
        assert_ne!(
            base,
            scope_digest(
                &["fetch", "fs"],
                &FsScope::default(),
                &HttpScope::scoped(),
                ["HOME"].into_iter(),
                cwd
            )
        );
        assert_ne!(
            base,
            scope_digest(
                &["fetch", "fs"],
                &FsScope::default(),
                &HttpScope::default(),
                ["PATH"].into_iter(),
                cwd
            )
        );
        assert_ne!(
            base,
            scope_digest(
                &["fetch", "fs"],
                &FsScope::default(),
                &HttpScope::default(),
                ["HOME"].into_iter(),
                Path::new("/elsewhere")
            )
        );
        assert_ne!(
            base,
            scope_digest(
                &["fetch", "fs"],
                &FsScope::default(),
                &HttpScope::scoped().deny_private_ips(false),
                ["HOME"].into_iter(),
                cwd
            )
        );
    }

    #[test]
    fn the_digest_does_not_mind_the_order_of_roots_hosts_or_keys() {
        let cwd = Path::new("/work");
        let one = scope_digest(
            &["fs"],
            &FsScope::roots(["/a", "/b"]),
            &HttpScope::scoped().allow_hosts(["a.test", "b.test"]),
            ["B", "A"].into_iter(),
            cwd,
        );
        let two = scope_digest(
            &["fs"],
            &FsScope::roots(["/b", "/a"]),
            &HttpScope::scoped().allow_hosts(["b.test", "a.test"]),
            ["A", "B"].into_iter(),
            cwd,
        );
        assert_eq!(one, two);
    }
}
