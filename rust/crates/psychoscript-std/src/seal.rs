//! Sealing part of what a program reads: the values at the paths of a JSON document, or what a pattern finds in
//! text, become handles, and the rest comes in as it is.
//!
//! A secret is often one field of something a program also needs to read: a token in a JSON file next to when it
//! expires, a key on one line of a configuration file, the credentials in a command's or an API's answer. A `seal`
//! names where the secrets are, and the host seals them before the VM sees the rest. fetch takes one for a response,
//! fs.read for a file and process.exec for a command's output: the same paths and patterns everywhere.
//!
//! It fails closed. A `seal` the library can't read is an error, never a read without it, and text that isn't what
//! the seal needs (JSON for paths, UTF-8 for a pattern) is withheld, with an error that says nothing of it.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use psychoscript::HostValue;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::convert::type_error;
use crate::secrets::Secrets;

/// The most a seal reads: what it seals is parsed or searched as a whole.
pub(crate) const MAX_SEALED: usize = 64 * 1024 * 1024;
/// The most JSON paths one `seal` option may name.
const MAX_SEAL_PATHS: usize = 64;
/// The most steps one JSON seal path may have (covers every nesting depth `serde_json`'s 128-level limit parses).
const MAX_PATH_STEPS: usize = 128;

/// One step of a path into a JSON document: "$.a.b[0].*".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    Key(String),
    Index(usize),
    Any,
}

/// Compiled trie of JSON seal paths: avoids per-node vector allocations while one branch is active and
/// uses `BTreeMap` so values are sealed in deterministic document order (sorted keys and ascending indices).
#[derive(Debug, Default)]
pub(crate) struct PathTrie {
    seal_all: bool,
    keys: BTreeMap<String, PathTrie>,
    indices: BTreeMap<usize, PathTrie>,
    any: Option<Box<PathTrie>>,
}

impl PathTrie {
    fn insert(&mut self, steps: &[Step]) {
        if self.seal_all {
            return;
        }
        let Some((first, rest)) = steps.split_first() else {
            self.seal_all = true;
            self.keys.clear();
            self.indices.clear();
            self.any = None;
            return;
        };
        match first {
            Step::Key(key) => self.keys.entry(key.clone()).or_default().insert(rest),
            Step::Index(index) => self.indices.entry(*index).or_default().insert(rest),
            Step::Any => self.any.get_or_insert_with(Box::default).insert(rest),
        }
    }
}

enum PathError {
    Invalid,
    TooDeep,
}

/// The steps of a path: "$" and then ".key", ".*", "[0]" or "[*]", as many as it has. A key is any text up to the
/// next "." or "[", and an index is ASCII digits. Anything else is no path, so a path the library reads differently
/// from how it was meant never seals less than was asked.
fn parse_path_checked(path: &str) -> Result<Vec<Step>, PathError> {
    let mut steps = Vec::new();
    let mut rest = path.strip_prefix('$').ok_or(PathError::Invalid)?;
    while !rest.is_empty() {
        let step = if let Some(after) = rest.strip_prefix('.') {
            let end = after.find(['.', '[', ']']).unwrap_or(after.len());
            let step = match &after[..end] {
                "" => return Err(PathError::Invalid),
                "*" => Step::Any,
                key => Step::Key(key.to_owned()),
            };
            rest = &after[end..];
            step
        } else {
            let (index, after) = rest
                .strip_prefix('[')
                .ok_or(PathError::Invalid)?
                .split_once(']')
                .ok_or(PathError::Invalid)?;
            let step = match index {
                "*" => Step::Any,
                digits
                    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    Step::Index(digits.parse().map_err(|_| PathError::Invalid)?)
                }
                _ => return Err(PathError::Invalid),
            };
            rest = after;
            step
        };
        if steps.len() == MAX_PATH_STEPS {
            return Err(PathError::TooDeep);
        }
        steps.push(step);
    }
    Ok(steps)
}

/// The most values one read seals. A file or a response with more secrets than this is not what a seal is for, and
/// each handle takes more room than what it stands for.
pub(crate) const MAX_SEALS: usize = 64 * 1024;

/// Counts the values a seal makes handles of, refuses past [`MAX_SEALS`], and keeps the handles it made.
struct Sealer<'a> {
    secrets: &'a dyn Secrets,
    count: usize,
    made: HashSet<String>,
}

impl Sealer<'_> {
    fn new(secrets: &dyn Secrets) -> Sealer<'_> {
        Sealer {
            secrets,
            count: 0,
            made: HashSet::new(),
        }
    }

    fn seal(&mut self, secret: Zeroizing<Vec<u8>>) -> Result<String, Unsealable> {
        self.count += 1;
        if self.count > MAX_SEALS {
            return Err(Unsealable::TooMany);
        }
        let handle = self.secrets.seal(secret);
        self.made.insert(handle.clone());
        Ok(handle)
    }

    /// Seals every value under a node: a string as its text, a number or a boolean as its JSON. Null, and the keys of
    /// an object, stay.
    fn seal_all(&mut self, value: &mut Value) -> Result<(), Unsealable> {
        match value {
            Value::String(text) => {
                let secret = Zeroizing::new(std::mem::take(text).into_bytes());
                *text = self.seal(secret)?;
            }
            Value::Number(_) | Value::Bool(_) => {
                let secret = Zeroizing::new(value.to_string().into_bytes());
                *value = Value::String(self.seal(secret)?);
            }
            Value::Array(items) => {
                for item in items {
                    self.seal_all(item)?;
                }
            }
            Value::Object(map) => {
                for item in map.values_mut() {
                    self.seal_all(item)?;
                }
            }
            Value::Null => {}
        }
        Ok(())
    }

    /// Seals every value at or under any of the active trie nodes, each once: active nodes are followed together,
    /// in one walk, so paths that overlap or repeat never seal a handle again.
    fn seal_at(&mut self, value: &mut Value, nodes: &[&PathTrie]) -> Result<(), Unsealable> {
        if nodes.iter().any(|node| node.seal_all) {
            return self.seal_all(value);
        }
        match value {
            Value::Object(map) => {
                if let [node] = nodes {
                    match &node.any {
                        None => {
                            if map.len() <= node.keys.len() {
                                for (key, inner) in map.iter_mut() {
                                    if let Some(sub) = node.keys.get(key) {
                                        self.seal_at(inner, &[sub])?;
                                    }
                                }
                            } else {
                                for (key, sub) in &node.keys {
                                    if let Some(inner) = map.get_mut(key) {
                                        self.seal_at(inner, &[sub])?;
                                    }
                                }
                            }
                        }
                        Some(any) if node.keys.is_empty() => {
                            for inner in map.values_mut() {
                                self.seal_at(inner, &[any.as_ref()])?;
                            }
                        }
                        Some(any) => {
                            for (key, inner) in map.iter_mut() {
                                if let Some(sub) = node.keys.get(key) {
                                    self.seal_at(inner, &[any.as_ref(), sub])?;
                                } else {
                                    self.seal_at(inner, &[any.as_ref()])?;
                                }
                            }
                        }
                    }
                } else {
                    // Every trie node has a single parent and `keys`/`any` children are disjoint, so active
                    // nodes are always pairwise distinct and need no deduplication scan.
                    let any_next: Vec<&PathTrie> = nodes
                        .iter()
                        .filter_map(|node| node.any.as_deref())
                        .collect();
                    let key_nodes: Vec<&PathTrie> = nodes
                        .iter()
                        .copied()
                        .filter(|node| !node.keys.is_empty())
                        .collect();
                    if key_nodes.is_empty() {
                        if !any_next.is_empty() {
                            for inner in map.values_mut() {
                                self.seal_at(inner, &any_next)?;
                            }
                        }
                    } else {
                        for (key, inner) in map.iter_mut() {
                            let mut next: Vec<&PathTrie> = Vec::new();
                            for node in &key_nodes {
                                if let Some(sub) = node.keys.get(key) {
                                    next.push(sub);
                                }
                            }
                            if next.is_empty() {
                                if !any_next.is_empty() {
                                    self.seal_at(inner, &any_next)?;
                                }
                            } else {
                                next.extend_from_slice(&any_next);
                                self.seal_at(inner, &next)?;
                            }
                        }
                    }
                }
            }
            Value::Array(items) => {
                if let [node] = nodes {
                    match &node.any {
                        None => {
                            for (&index, sub) in &node.indices {
                                if let Some(inner) = items.get_mut(index) {
                                    self.seal_at(inner, &[sub])?;
                                }
                            }
                        }
                        Some(any) if node.indices.is_empty() => {
                            for inner in items.iter_mut() {
                                self.seal_at(inner, &[any.as_ref()])?;
                            }
                        }
                        Some(any) => {
                            for (index, inner) in items.iter_mut().enumerate() {
                                if let Some(sub) = node.indices.get(&index) {
                                    self.seal_at(inner, &[any.as_ref(), sub])?;
                                } else {
                                    self.seal_at(inner, &[any.as_ref()])?;
                                }
                            }
                        }
                    }
                } else {
                    let any_next: Vec<&PathTrie> = nodes
                        .iter()
                        .filter_map(|node| node.any.as_deref())
                        .collect();
                    let idx_nodes: Vec<&PathTrie> = nodes
                        .iter()
                        .copied()
                        .filter(|node| !node.indices.is_empty())
                        .collect();
                    if idx_nodes.is_empty() {
                        if !any_next.is_empty() {
                            for inner in items.iter_mut() {
                                self.seal_at(inner, &any_next)?;
                            }
                        }
                    } else {
                        for (index, inner) in items.iter_mut().enumerate() {
                            let mut next: Vec<&PathTrie> = Vec::new();
                            for node in &idx_nodes {
                                if let Some(sub) = node.indices.get(&index) {
                                    next.push(sub);
                                }
                            }
                            if next.is_empty() {
                                if !any_next.is_empty() {
                                    self.seal_at(inner, &any_next)?;
                                }
                            } else {
                                next.extend_from_slice(&any_next);
                                self.seal_at(inner, &next)?;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// What a match seals: the ranges its groups captured, or the whole match when the pattern has no groups. A group
/// that took no part in the match, or matched nothing, seals nothing: an empty handle would stand for no secret.
fn captured(found: &regress::Match) -> impl Iterator<Item = Range<usize>> + '_ {
    let whole = found.captures.is_empty().then(|| found.range());
    whole
        .into_iter()
        .chain(found.captures.iter().flatten().cloned())
        .filter(|range| !range.is_empty())
}

/// The ranges in order, those that overlap made one: a group inside another, or a lookaround's group that reaches
/// into another match, is sealed with it.
fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
    let mut out: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match out.last_mut() {
            Some(last) if range.start < last.end => last.end = last.end.max(range.end),
            _ => out.push(range),
        }
    }
    out
}

/// Why text can't be sealed. It says nothing of the text: not even where it stops being JSON, which could be inside a
/// secret.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unsealable {
    /// Paths were asked for, and the text is not JSON.
    NotJson,
    /// A pattern was asked for, and the bytes are not UTF-8 text.
    NotText,
    /// The text is longer than [`MAX_SEALED`].
    TooLarge,
    /// There is more to seal than [`MAX_SEALS`] values.
    TooMany,
}

impl Unsealable {
    /// The error's message, for "what" was read: "the response", a file's path.
    pub(crate) fn message(&self, what: &str) -> String {
        match self {
            Unsealable::NotJson => format!("{what} is not JSON, so its paths can't be sealed"),
            Unsealable::NotText => format!("{what} is not UTF-8 text, so a pattern can't seal it"),
            Unsealable::TooLarge => format!(
                "{what} is larger than {} MiB, so it can't be sealed",
                MAX_SEALED / 1024 / 1024
            ),
            Unsealable::TooMany => {
                format!("{what} has more than {MAX_SEALS} values to seal, so it isn't sealed")
            }
        }
    }
}

/// Text with its secrets sealed, and where in it the handles the seal made stand.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Sealed {
    pub(crate) text: String,
    pub(crate) handles: Vec<Range<usize>>,
}

/// Each value of a document that isn't one of the handles `made`, and each key, with what `keep_out` gives back for
/// its text in its place.
fn keep_out_of(
    value: &mut Value,
    made: &HashSet<String>,
    keep_out: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
) {
    let kept = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    match value {
        Value::String(text) => {
            if !made.contains(text.as_str())
                && let Some(out) = keep_out(text.as_bytes())
            {
                *text = kept(out);
            }
        }
        Value::Number(_) | Value::Bool(_) | Value::Null => {
            if let Some(out) = keep_out(value.to_string().as_bytes()) {
                *value = Value::String(kept(out));
            }
        }
        Value::Array(items) => {
            for item in items {
                keep_out_of(item, made, keep_out);
            }
        }
        Value::Object(map) => {
            for (key, mut item) in std::mem::take(map) {
                keep_out_of(&mut item, made, keep_out);
                let key = keep_out(key.as_bytes()).map_or(key, kept);
                map.insert(key, item);
            }
        }
    }
}

/// A JSON document written as serde_json writes it, noting where each string that is one of `made` stands.
fn write_json(
    value: &Value,
    made: &HashSet<String>,
    out: &mut String,
    handles: &mut Vec<Range<usize>>,
) {
    match value {
        Value::String(text) => {
            let start = out.len();
            out.push_str(&Value::String(text.clone()).to_string());
            if made.contains(text) {
                handles.push(start..out.len());
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_json(item, made, out, handles);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (at, (key, item)) in map.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_json(item, made, out, handles);
            }
            out.push('}');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// Where the secrets of what a program reads are.
#[derive(Debug)]
pub(crate) enum Seal {
    /// The values at or under each path of a JSON document: "$.token", "$.items[*].secret".
    Paths(PathTrie),
    /// What each match of a pattern captures in text: its groups, or the whole match when it has none.
    Pattern(regress::Regex),
}

impl Seal {
    /// The `seal` option, when the program gave one (`field` makes undefined and null no option): a list of at most
    /// [`MAX_SEAL_PATHS`] paths (each at most [`MAX_PATH_STEPS`] steps), or a RegExp. Anything else is an error, a
    /// labeled value too, so a seal the library can't read never lets the text through without it. So is a list of
    /// no paths, and a path or a pattern with an unpaired surrogate, which has no UTF-8 form to read it in as it was
    /// written.
    pub(crate) fn of(value: Option<&HostValue>) -> Result<Option<Seal>, HostValue> {
        let refused =
            || type_error("seal is a list of JSON paths, such as [\"$.token\"], or a RegExp");
        let bad_path = |path: &psychoscript::HostString| {
            type_error(format!(
                "{:?} is not a path such as $.a.b[0], $[*].secret or $.items[*].secret",
                path.to_string_lossy()
            ))
        };
        match value {
            None => Ok(None),
            Some(HostValue::Array(items)) if items.is_empty() => Err(type_error(
                "seal is a list of at least one JSON path, such as [\"$.token\"]",
            )),
            Some(HostValue::Array(items)) if items.len() > MAX_SEAL_PATHS => Err(type_error(
                format!("seal takes at most {MAX_SEAL_PATHS} JSON paths"),
            )),
            Some(HostValue::Array(items)) => {
                let mut trie = PathTrie::default();
                for item in items {
                    let Some(HostValue::String(path)) = item else {
                        return Err(refused());
                    };
                    let text = path.as_str().ok_or_else(|| bad_path(path))?;
                    let steps = parse_path_checked(text).map_err(|error| match error {
                        PathError::Invalid => bad_path(path),
                        PathError::TooDeep => {
                            type_error(format!("a seal path has at most {MAX_PATH_STEPS} steps"))
                        }
                    })?;
                    trie.insert(&steps);
                }
                Ok(Some(Seal::Paths(trie)))
            }
            // The flags that say how to match; "g", "y" and "d" say nothing here, as every match is sealed.
            Some(HostValue::RegExp { source, flags }) => {
                let source = source.as_str().ok_or_else(|| {
                    type_error("the pattern has an unpaired surrogate, so it can't seal")
                })?;
                regress::Regex::with_flags(source, flags.as_str())
                    .map(|pattern| Some(Seal::Pattern(pattern)))
                    .map_err(|error| type_error(format!("the pattern can't seal: {error}")))
            }
            Some(_) => Err(refused()),
        }
    }

    /// The text with its secrets sealed. For paths it is the JSON document written again, with a handle in place of
    /// each value sealed. For a pattern it is the text with a handle in place of each capture, and the rest as it
    /// was. Text of nothing but whitespace holds nothing to seal and comes back as it is.
    pub(crate) fn apply(&self, data: &[u8], secrets: &dyn Secrets) -> Result<String, Unsealable> {
        self.apply_near(data, secrets, &[], &|_| None)
            .map(|sealed| sealed.text)
    }

    /// The text with its secrets sealed, and where its handles stand. A capture of a pattern that overlaps one of
    /// `near` (ranges of `data`) is sealed with all of it, so what the capture leaves of it isn't left in the text.
    ///
    /// For paths, `keep_out` is given the text of each value that isn't sealed (a string's, unescaped, or a number's,
    /// a boolean's or null's JSON) and each key, and what it gives back, when it gives anything, stands in its place
    /// as a string, before the document is written again. So what it takes out never meets JSON's escapes, and what
    /// it puts in can't break the document. A pattern's text is the caller's to keep out of, around the handles.
    pub(crate) fn apply_near(
        &self,
        data: &[u8],
        secrets: &dyn Secrets,
        near: &[Range<usize>],
        keep_out: &dyn Fn(&[u8]) -> Option<Vec<u8>>,
    ) -> Result<Sealed, Unsealable> {
        if data.len() > MAX_SEALED {
            return Err(Unsealable::TooLarge);
        }
        let mut sealer = Sealer::new(secrets);
        match self {
            Seal::Paths(trie) => {
                if data.iter().all(u8::is_ascii_whitespace) {
                    let text = match keep_out(data) {
                        Some(kept) => String::from_utf8_lossy(&kept).into_owned(),
                        None => {
                            String::from_utf8(data.to_vec()).map_err(|_| Unsealable::NotText)?
                        }
                    };
                    return Ok(Sealed {
                        text,
                        handles: Vec::new(),
                    });
                }
                let mut document: Value =
                    serde_json::from_slice(data).map_err(|_| Unsealable::NotJson)?;
                sealer.seal_at(&mut document, &[trie])?;
                keep_out_of(&mut document, &sealer.made, keep_out);
                let (mut text, mut handles) = (String::with_capacity(data.len()), Vec::new());
                write_json(&document, &sealer.made, &mut text, &mut handles);
                Ok(Sealed { text, handles })
            }
            Seal::Pattern(pattern) => {
                let text = std::str::from_utf8(data).map_err(|_| Unsealable::NotText)?;
                let mut ranges = Vec::new();
                for found in pattern.find_iter(text) {
                    ranges.extend(captured(&found));
                    if ranges.len() > MAX_SEALS {
                        return Err(Unsealable::TooMany);
                    }
                }
                let mut ranges = merged(ranges);
                if !near.is_empty() && !ranges.is_empty() {
                    let touching = near
                        .iter()
                        .filter(|close| {
                            ranges
                                .iter()
                                .any(|range| close.start < range.end && range.start < close.end)
                        })
                        // A secret can start or end inside a character, and a handle stands for whole ones.
                        .map(|close| floor(text, close.start)..ceil(text, close.end));
                    ranges.extend(touching.collect::<Vec<_>>());
                    ranges = merged(ranges);
                }
                let mut out = Vec::with_capacity(data.len());
                let mut handles = Vec::with_capacity(ranges.len());
                let mut at = 0;
                for range in ranges {
                    out.extend_from_slice(&data[at..range.start]);
                    let secret = Zeroizing::new(data[range.clone()].to_vec());
                    let handle = sealer.seal(secret)?;
                    handles.push(out.len()..out.len() + handle.len());
                    out.extend_from_slice(handle.as_bytes());
                    at = range.end;
                }
                out.extend_from_slice(&data[at..]);
                let text = String::from_utf8(out).map_err(|_| Unsealable::NotText)?;
                Ok(Sealed { text, handles })
            }
        }
    }
}

/// The start of the character at or before a byte of the text.
fn floor(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The end of the character a byte of the text is in.
fn ceil(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecrets;
    use psychoscript::HostString;

    fn parse_path(path: &str) -> Option<Vec<Step>> {
        parse_path_checked(path).ok()
    }

    #[test]
    fn a_path_names_keys_indexes_and_wildcards() {
        assert_eq!(
            parse_path("$.a.b[0].*"),
            Some(vec![
                Step::Key("a".to_owned()),
                Step::Key("b".to_owned()),
                Step::Index(0),
                Step::Any
            ])
        );
        assert_eq!(parse_path("$"), Some(Vec::new()));
        assert_eq!(
            parse_path("$.items[*].secret").map(|steps| steps.len()),
            Some(3)
        );
        assert_eq!(parse_path("a.b"), None);
        assert_eq!(parse_path("$.a[x]"), None);
        // A path into a document that is an array starts with an index, and nothing between "$" and its first step
        // is skipped.
        assert_eq!(
            parse_path("$[*].secret"),
            Some(vec![Step::Any, Step::Key("secret".to_owned())])
        );
        assert_eq!(
            parse_path("$[0].secret"),
            Some(vec![Step::Index(0), Step::Key("secret".to_owned())])
        );
        assert_eq!(parse_path("$[0]"), Some(vec![Step::Index(0)]));
        assert_eq!(
            parse_path("$[*][1].secret"),
            Some(vec![
                Step::Any,
                Step::Index(1),
                Step::Key("secret".to_owned())
            ])
        );
        for wrong in [
            "$foo.bar", "$secret", "$.", "$..a", "$.a.", "$[+0]", "$[-1]", "$[ 0]", "$[]", "$[0",
            "$.a]", "$[0]x", "$.a[0]b", "$a[0]",
        ] {
            assert_eq!(parse_path(wrong), None, "{wrong}");
        }
    }

    fn paths(list: &[&str]) -> Seal {
        Seal::of(Some(&HostValue::array(
            list.iter().map(|path| HostValue::from(*path)),
        )))
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_path_into_an_array_document_seals_its_items() {
        let secrets = MemorySecrets::new();
        for path in ["$[*].secret", "$[0].secret"] {
            let sealed = paths(&[path])
                .apply(br#"[{"secret":"ROOT_ARR_SECRET_0","id":1}]"#, &secrets)
                .unwrap();
            assert!(!sealed.contains("ROOT_ARR_SECRET_0"), "{path}: {sealed}");
            assert!(sealed.contains(r#""id":1"#), "{path}: {sealed}");
        }
        // "$[0]" seals the first item, not the whole document.
        let first = paths(&["$[0]"]).apply(br#"["S0","P1"]"#, &secrets).unwrap();
        assert!(!first.contains("S0") && first.contains("\"P1\""), "{first}");
    }

    #[test]
    fn paths_that_overlap_or_repeat_seal_each_value_once() {
        let secrets = MemorySecrets::new();
        for list in [
            &["$.credentials", "$.credentials.accessToken"][..],
            &["$.credentials.accessToken", "$.credentials"],
            &["$.a", "$.a"],
            &["$.*", "$.a", "$.credentials.*"],
        ] {
            let sealed = paths(list)
                .apply(
                    br#"{"a":"A_SECRET","credentials":{"accessToken":"TOKEN","n":7}}"#,
                    &secrets,
                )
                .unwrap();
            let document: Value = serde_json::from_str(&sealed).unwrap();
            let reveal = |value: &Value| {
                secrets
                    .reveal(value.as_str().unwrap().as_bytes())
                    .unwrap()
                    .bytes
                    .to_vec()
            };
            assert_eq!(
                reveal(&document["credentials"]["accessToken"]),
                b"TOKEN",
                "{list:?}"
            );
            if list.contains(&"$.a") {
                assert_eq!(reveal(&document["a"]), b"A_SECRET", "{list:?}");
            }
        }
    }

    #[test]
    fn a_sealed_document_is_written_as_serde_json_writes_it_and_says_where_its_handles_are() {
        let secrets = MemorySecrets::new();
        let data = br#"{"b":1.5,"a":[1,"x\"y\u0001",null,true,{"c":"d\\e"}],"k":"sk","n":-2e3}"#;
        let sealed = paths(&["$.k", "$.a[1]"])
            .apply_near(data, &secrets, &[], &|_| None)
            .unwrap();
        let mut document: Value = serde_json::from_slice(data).unwrap();
        document["k"] =
            Value::from(&sealed.text[sealed.handles[1].start + 1..sealed.handles[1].end - 1]);
        document["a"][1] =
            Value::from(&sealed.text[sealed.handles[0].start + 1..sealed.handles[0].end - 1]);
        assert_eq!(sealed.text, document.to_string());
        let revealed: Vec<Vec<u8>> = sealed
            .handles
            .iter()
            .map(|range| {
                let handle = &sealed.text[range.start + 1..range.end - 1];
                secrets.reveal(handle.as_bytes()).unwrap().bytes.to_vec()
            })
            .collect();
        assert_eq!(revealed, [b"x\"y\x01".to_vec(), b"sk".to_vec()]);
    }

    #[test]
    fn a_match_of_nothing_seals_nothing() {
        let secrets = MemorySecrets::new();
        let whole = pattern(r"(.*)", "").apply(b"SECRET", &secrets).unwrap();
        assert_eq!(whole.matches("__secret_").count(), 1, "{whole}");
        assert_eq!(
            secrets.reveal(whole.as_bytes()).unwrap().bytes.as_slice(),
            b"SECRET"
        );
        let twice = pattern(r"()()", "").apply(b"abc", &secrets).unwrap();
        assert_eq!(twice, "abc");
        let empty = pattern("", "").apply(b"abc", &secrets).unwrap();
        assert_eq!(empty, "abc");
    }

    #[test]
    fn more_values_than_a_seal_makes_handles_of_is_an_error() {
        let secrets = MemorySecrets::new();
        let text = "x".repeat(MAX_SEALS + 1);
        assert_eq!(
            pattern(r".", "").apply(text.as_bytes(), &secrets),
            Err(Unsealable::TooMany)
        );
        let document = serde_json::to_string(&vec!["s"; MAX_SEALS + 1]).unwrap();
        assert_eq!(
            paths(&["$[*]"]).apply(document.as_bytes(), &secrets),
            Err(Unsealable::TooMany)
        );
        let fits = serde_json::to_string(&vec!["s"; MAX_SEALS]).unwrap();
        assert!(paths(&["$[*]"]).apply(fits.as_bytes(), &secrets).is_ok());
    }

    #[test]
    fn sealing_replaces_every_value_under_a_path_and_nothing_else() {
        let secrets = MemorySecrets::new();
        let mut document: Value = serde_json::from_str(
            r#"{"id":"we_1","secret":"whsec_abc","keys":[{"value":"k1","n":1},{"value":"k2","n":2}],"fields":{"a":"x","b":{"c":"y"}},"pin":4711,"on":true,"none":null}"#,
        )
        .unwrap();
        let mut trie = PathTrie::default();
        for path in [
            "$.secret",
            "$.keys[*].value",
            "$.fields",
            "$.pin",
            "$.on",
            "$.none",
        ] {
            trie.insert(&parse_path(path).unwrap());
        }
        Sealer::new(&secrets)
            .seal_at(&mut document, &[&trie])
            .unwrap();
        let text = document.to_string();
        for plain in ["whsec_abc", "k1", "k2", "\"x\"", "\"y\"", "4711", "true"] {
            assert!(!text.contains(plain), "{plain} is still in {text}");
        }
        assert_eq!(document["id"], "we_1");
        assert_eq!(document["keys"][1]["n"], 2);
        assert_eq!(document["none"], Value::Null);
        let reveal = |value: &Value| {
            secrets
                .reveal(value.as_str().unwrap().as_bytes())
                .unwrap()
                .bytes
                .to_vec()
        };
        assert_eq!(reveal(&document["secret"]), b"whsec_abc");
        // A number or a boolean is sealed as its JSON.
        assert_eq!(reveal(&document["pin"]), b"4711");
        assert_eq!(reveal(&document["on"]), b"true");
    }

    fn pattern(source: &str, flags: &str) -> Seal {
        Seal::of(Some(&HostValue::RegExp {
            source: source.into(),
            flags: flags.to_owned(),
        }))
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_pattern_seals_what_its_groups_capture_or_its_whole_match() {
        let secrets = MemorySecrets::new();
        let text = "[default]\naws_access_key_id = AKIDEXAMPLE\naws_secret_access_key = wJalr/K7MDENG\n\n[other]\naws_secret_access_key=second+key\n";
        let sealed = pattern(r"^aws_secret_access_key\s*=\s*(.+)$", "m")
            .apply(text.as_bytes(), &secrets)
            .unwrap();
        assert!(!sealed.contains("wJalr/K7MDENG") && !sealed.contains("second+key"));
        assert!(
            sealed.contains("aws_access_key_id = AKIDEXAMPLE\naws_secret_access_key = __secret_")
        );
        let handles: Vec<&str> = sealed
            .lines()
            .filter_map(|line| line.split_once('=').map(|(_, value)| value.trim()))
            .filter(|value| value.starts_with("__secret_"))
            .collect();
        let revealed: Vec<Vec<u8>> = handles
            .iter()
            .map(|handle| secrets.reveal(handle.as_bytes()).unwrap().bytes.to_vec())
            .collect();
        assert_eq!(
            revealed,
            [b"wJalr/K7MDENG".to_vec(), b"second+key".to_vec()]
        );
        // Without groups the whole match is sealed; a group inside another is sealed with it, once.
        let whole = pattern(r"sk_live_\w+", "")
            .apply(b"key: sk_live_abc, again sk_live_def.", &secrets)
            .unwrap();
        assert!(!whole.contains("sk_live"), "{whole}");
        assert_eq!(whole.matches("__secret_").count(), 2);
        let nested = pattern(r"token=((\w+)-(\w+))", "")
            .apply(b"token=abc-def;", &secrets)
            .unwrap();
        assert_eq!(nested.matches("__secret_").count(), 1);
        let (_, handle) = nested.split_once('=').unwrap();
        assert_eq!(
            secrets
                .reveal(handle.trim_end_matches(';').as_bytes())
                .unwrap()
                .bytes
                .as_slice(),
            b"abc-def"
        );
        // A lookbehind's group reaches back before its match, and is sealed all the same.
        let behind = pattern(r"(?<=pw:(\w+))!", "")
            .apply(b"pw:hunter2!", &secrets)
            .unwrap();
        assert!(!behind.contains("hunter2"), "{behind}");
        // A pattern that finds nothing changes nothing.
        let none = pattern(r"password=(\S+)", "i")
            .apply(b"nothing here", &secrets)
            .unwrap();
        assert_eq!(none, "nothing here");
    }

    #[test]
    fn what_a_seal_cannot_read_is_withheld() {
        let secrets = MemorySecrets::new();
        let paths = Seal::of(Some(&HostValue::array([HostValue::from("$.token")])))
            .unwrap()
            .unwrap();
        assert_eq!(
            paths.apply(b"token = abc\n", &secrets),
            Err(Unsealable::NotJson)
        );
        assert_eq!(
            pattern(r"(x)", "").apply(b"x\xff", &secrets),
            Err(Unsealable::NotText)
        );
        assert_eq!(paths.apply(b" \n\t", &secrets).unwrap(), " \n\t");
        // Where it stops being JSON could be inside a secret: the error doesn't say.
        let bad = b"{\"token\": \"abc\x01def\"}";
        assert_eq!(paths.apply(bad, &secrets), Err(Unsealable::NotJson));
        assert_eq!(
            Unsealable::NotJson.message("token.json"),
            "token.json is not JSON, so its paths can't be sealed"
        );
        // A seal the library can't read is an error, never no seal.
        for value in [
            HostValue::from("$.token"),
            HostValue::Bool(true),
            HostValue::array([HostValue::from("$.a"), HostValue::from(1.0)]),
            HostValue::Array(vec![None]),
            HostValue::object([("pattern", HostValue::from("x=(.*)"))]),
            HostValue::Array(Vec::new()),
            HostValue::array([HostValue::from("$foo.bar")]),
            HostValue::array([HostValue::String(HostString::from_utf16(&[
                u16::from(b'$'),
                u16::from(b'.'),
                0xd800,
            ]))]),
            HostValue::RegExp {
                source: HostString::from_utf16(&[0xd800, u16::from(b'(')]),
                flags: String::new(),
            },
        ] {
            assert!(Seal::of(Some(&value)).is_err(), "{value:?}");
        }
        assert!(Seal::of(None).unwrap().is_none());
        assert!(
            Seal::of(Some(&HostValue::array([HostValue::from("token")]))).is_err(),
            "a path starts at $"
        );
    }

    #[test]
    fn seal_caps_path_count_and_depth_and_handles_overlapping_trie_branches() {
        let at_limit = HostValue::array((0..64).map(|i| HostValue::from(format!("$.k{i}"))));
        assert!(Seal::of(Some(&at_limit)).is_ok());

        let over_limit = HostValue::array((0..65).map(|i| HostValue::from(format!("$.k{i}"))));
        let err = Seal::of(Some(&over_limit)).expect_err("over 64 paths must be rejected");
        assert!(
            format!("{err:?}").contains("at most 64"),
            "unexpected error: {err:?}"
        );

        let deep_ok = HostValue::array([HostValue::from(format!("${}", ".a".repeat(128)))]);
        assert!(Seal::of(Some(&deep_ok)).is_ok());

        let deep_over = HostValue::array([HostValue::from(format!("${}", ".a".repeat(129)))]);
        let err = Seal::of(Some(&deep_over)).expect_err("over 128 path steps must be rejected");
        assert!(
            format!("{err:?}").contains("at most 128"),
            "unexpected error: {err:?}"
        );

        // Overlapping wildcard + exact paths across multiple levels seal every target exactly once.
        let secrets = MemorySecrets::new();
        let overlapping = paths(&["$.*.a.b", "$.x.*.b", "$.x.a.*", "$.y", "$.*.k"]);
        let input =
            br#"{"x":{"a":{"b":"s1","c":"s2"}},"y":{"k":"s3","z":"s4"},"w":{"k":"s5","p":"ok"}}"#;
        let out: Value =
            serde_json::from_str(&overlapping.apply(input, &secrets).unwrap()).unwrap();
        let reveal = |v: &Value| {
            String::from_utf8(
                secrets
                    .reveal(v.as_str().unwrap().as_bytes())
                    .unwrap()
                    .bytes
                    .to_vec(),
            )
            .unwrap()
        };
        assert_eq!(reveal(&out["x"]["a"]["b"]), "s1");
        assert_eq!(reveal(&out["x"]["a"]["c"]), "s2");
        assert_eq!(reveal(&out["y"]["k"]), "s3");
        assert_eq!(reveal(&out["y"]["z"]), "s4");
        assert_eq!(reveal(&out["w"]["k"]), "s5");
        assert_eq!(out["w"]["p"], "ok");

        // Overlapping array wildcard + exact index seals each element once.
        let arr_overlap = paths(&["$[0]", "$[*].secret"]);
        let arr_in = br#"[{"secret":"a1","other":"a2"},{"secret":"a3","public":"ok"}]"#;
        let arr_out: Value =
            serde_json::from_str(&arr_overlap.apply(arr_in, &secrets).unwrap()).unwrap();
        assert_eq!(reveal(&arr_out[0]["secret"]), "a1");
        assert_eq!(reveal(&arr_out[0]["other"]), "a2");
        assert_eq!(reveal(&arr_out[1]["secret"]), "a3");
        assert_eq!(arr_out[1]["public"], "ok");
    }
}
