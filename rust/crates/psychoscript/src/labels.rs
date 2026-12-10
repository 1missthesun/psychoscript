//! Value labels (Rust only, opt-in with [`Runtime::labels`](crate::Runtime::labels)): host-defined labels on program
//! values, carried by what the program computes from them, and a hook the host answers when a labeled value decides
//! the program's control flow. `rust/LABELS.md` describes the model and what each operation does with a labeled value.
//!
//! These are the host's types. The VM's side, built only with the `labels` feature, is `label_vm.rs`.

use std::fmt;
use std::sync::Arc;

use crate::host_function::Failure;

/// A host-defined label: an opaque name, such as `pending:bucket.arn` or `secret:stripe`, or a small payload or id
/// the host encodes as text. The VM only compares labels and keeps them in sets.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label(Arc<str>);

impl Label {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Label(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Label {
    fn from(s: &str) -> Self {
        Label::new(s)
    }
}

impl AsRef<str> for Label {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for Label {
    fn from(s: String) -> Self {
        Label::new(s)
    }
}

/// A set of labels, sorted and without duplicates. Cheap to clone.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct Labels(Arc<[Label]>);

impl Labels {
    pub fn new<L: Into<Label>>(labels: impl IntoIterator<Item = L>) -> Self {
        let mut v: Vec<Label> = labels.into_iter().map(Into::into).collect();
        v.sort();
        v.dedup();
        Labels(v.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Label> {
        self.0.iter()
    }

    pub fn contains(&self, label: &str) -> bool {
        self.0.binary_search_by(|l| l.as_str().cmp(label)).is_ok()
    }

    /// Whether any label's name starts with `prefix`.
    pub fn any_prefixed(&self, prefix: &str) -> bool {
        self.0.iter().any(|l| l.as_str().starts_with(prefix))
    }

    /// The labels of both sets.
    pub fn union(&self, other: &Labels) -> Labels {
        if other.is_empty() || Arc::ptr_eq(&self.0, &other.0) {
            return self.clone();
        }
        if self.is_empty() {
            return other.clone();
        }
        let (mut a, mut b) = (self.0.iter().peekable(), other.0.iter().peekable());
        let mut out = Vec::with_capacity(self.len() + other.len());
        loop {
            match (a.peek(), b.peek()) {
                (Some(x), Some(y)) => match x.cmp(y) {
                    std::cmp::Ordering::Less => out.push(a.next().cloned()),
                    std::cmp::Ordering::Greater => out.push(b.next().cloned()),
                    std::cmp::Ordering::Equal => {
                        out.push(a.next().cloned());
                        b.next();
                    }
                },
                (Some(_), None) => out.push(a.next().cloned()),
                (None, Some(_)) => out.push(b.next().cloned()),
                (None, None) => break,
            }
        }
        Labels(out.into_iter().flatten().collect())
    }

    /// The labels `keep` keeps.
    pub fn retain(&self, keep: impl Fn(&Label) -> bool) -> Labels {
        Labels(self.0.iter().filter(|l| keep(l)).cloned().collect())
    }
}

impl<'a> IntoIterator for &'a Labels {
    type Item = &'a Label;
    type IntoIter = std::slice::Iter<'a, Label>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<L: Into<Label>> FromIterator<L> for Labels {
    fn from_iter<I: IntoIterator<Item = L>>(iter: I) -> Self {
        Labels::new(iter)
    }
}

impl fmt::Debug for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.iter()).finish()
    }
}

/// What a labeled value decided, for [`Decision::kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DecisionKind {
    /// A branch: `if`, `?:`, a loop's test, a `switch` case, `!` of a condition.
    Branch,
    /// `&&` or `||`.
    Logical,
    /// `??`, `?.`, or whether a default value applies (`x = 1` in parameters and destructuring).
    Nullish,
    /// Iterating a labeled value: `for-of`, `for-in`, `yield*`, a spread into a call, or a built-in that visits a
    /// labeled array or calls back for each of its elements.
    Iterate,
    /// A computed property key: `o[k]`, `k in o`, `delete o[k]`, a computed key in a literal or class.
    Key,
    /// A `Map`, `Set`, `WeakMap` or `WeakSet` key.
    MapKey,
    /// Calling a labeled function, or `new` with one.
    Callee,
    /// Throwing a labeled value.
    Throw,
    /// Sorting labeled values, with a comparator or without.
    Sort,
    /// A built-in with no label semantics given a labeled value ([`Decision::detail`] names it). If the hook allows
    /// it, the built-in runs on the values without their labels and its result carries them all.
    Builtin,
    /// The program's result holds labeled values (`labels` are all of theirs): if the hook allows it, it crosses to
    /// the host as data without them; a failure is the run's.
    Result,
}

/// A labeled value about to decide the program's control flow, for the hook of
/// [`Runtime::labels`](crate::Runtime::labels).
#[derive(Debug)]
#[non_exhaustive]
pub struct Decision<'a> {
    pub kind: DecisionKind,
    /// The labels of the value, or values, deciding.
    pub labels: &'a Labels,
    /// The 1-based line and column in the program, as [`Call::location`](crate::Call::location) gives them.
    pub location: Option<(u32, u32)>,
    /// The named module the decision is in (`Session::eval_module`, `HostCtx::eval_module`), whose lines
    /// `location` counts; `None` in the program itself.
    pub module: Option<&'a str>,
    /// What decides, where the kind alone doesn't say: the built-in's name for [`DecisionKind::Builtin`] and the
    /// callback built-ins' branches.
    pub detail: Option<&'a str>,
}

impl Decision<'_> {
    /// Whether [`Verdict::Take`] answers this decision: a [`DecisionKind::Branch`], [`DecisionKind::Logical`] or
    /// [`DecisionKind::Nullish`] one.
    pub fn takes_answer(&self) -> bool {
        matches!(
            self.kind,
            DecisionKind::Branch | DecisionKind::Logical | DecisionKind::Nullish
        )
    }
}

/// The hook's verdict on a [`Decision`] it lets the program go on with (a refusal is the hook's `Err`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// The program goes on, deciding by the value.
    Allow,
    /// The program goes on as if the deciding value's truthiness were this (for [`DecisionKind::Nullish`], as if the
    /// value were null or undefined when it is `true`), without reading the value: a host can run the program with
    /// each answer to preview both ways of a branch on a value it doesn't know yet. Only a decision that
    /// [`Decision::takes_answer`] takes it; for any other it is `Allow`.
    Take(bool),
    /// The run ends here with this failure, which the program can't catch: no `catch` or `finally` runs.
    Abort(Failure),
}

/// The host's answer to a [`Decision`]: a [`Verdict`] that lets the program go on (or ends the run), or a failure the
/// program throws there, which it can catch.
pub type LabelHook = dyn Fn(&Decision<'_>) -> Result<Verdict, Failure> + Send + Sync;
