# Value labels (Rust only)

Labels let a host mark values that come from it, follow them through everything the program computes from them,
and decide what happens when one of them would steer the program. They serve two kinds of host:

- **Pending and provenance** (an infrastructure tool): a resource's output that doesn't exist yet is a placeholder
  labeled `pending:<ref>`; an output that exists is labeled with where it came from. Whatever the program builds
  from them (```${bucket.arn}/*```, `name + "-logs"`, a record holding them) still says so when it reaches the next
  resource, and a branch on a pending value can stop the run there (a cut).
- **Secrecy and integrity** (code mode): a secret or untrusted result is labeled; the host sees the labels on every
  argument and result that carries them, and refuses control flow it doesn't trust.

Labels are opaque to the VM: it keeps sets of them and unions them. What a label means, and which decisions are
allowed, is the host's.

## Turning it on

Labels are behind the `labels` feature of the `psychoscript` crate, and then off for a runtime until it turns them on:

```toml
psychoscript = { version = "...", features = ["labels"] }
```

```rust
use psychoscript::{Decision, DecisionKind, Failure, HostFunction, HostValue, Labels, Runtime, Verdict};

let runtime = Runtime::make()
    .labels(|d: &Decision| {
        if d.labels.any_prefixed("pending:") {
            return Ok(Verdict::Abort(Failure::new("Cut", format!("{:?} on a value known after apply", d.kind))));
        }
        Ok(Verdict::Allow)
    })
    .globals(|_| [(
        "bucketArn",
        HostValue::from(HostFunction::new(|_, _| {
            HostValue::from("").labeled(Labels::new(["pending:bucket.arn"]))
        })),
    )]);
```

Without the feature the crate builds as if labels didn't exist: none of the code below is compiled, and the
dispatch loop is the same, instruction for instruction (the callgrind gate below). With the feature, a runtime that
doesn't call `Runtime::labels` makes no labeled value; its only cost is the code being there (see Performance).

## API

| What | Where |
|---|---|
| A label, a set of them | `Label` (an `Arc<str>`, `AsRef<str>`; encode ids or small payloads in it), `Labels` (sorted, deduplicated: `new`, `iter` and `&Labels: IntoIterator`, `contains(&str)`, `any_prefixed`, `union`, `retain`) |
| Turn labels on, with the hook | `Runtime::labels(hook)`, `hook: Fn(&Decision) -> Result<Verdict, Failure>` |
| What the hook answers | `Verdict::Allow`: the program goes on with the value. `Verdict::Take(answer)`: for a `Branch`, `Logical` or `Nullish` decision (`Decision::takes_answer`), the way the program goes, whatever the value (a host that previews both outcomes of a branch on a value it doesn't know yet runs the program twice); for any other kind it is `Allow`. `Verdict::Abort(failure)`: the run ends there with the failure's kind and message, and no `catch` or `finally` of the program runs. `Err(failure)`: the failure is thrown where the decision is |
| A host function's result with labels, anywhere in it | `HostValue::Labeled(Box<LabeledValue>)`, made with `HostValue::labeled(labels)` (never nested); `LabeledValue::value`, `labels`, `into_parts`. `HostValue` is `#[non_exhaustive]`, so a crate that matches on it builds the same with the feature on |
| Where labeled parts are in text | `LabeledValue::parts()` (`LabeledPart { start, end, labels }`, in UTF-16 code units), `LabeledValue::pieces()` (the text cut at the parts, each piece with its part's labels or `None`), and `Decision::value()` (see Labeled parts of text) |
| Labels on what a host function gets | each labeled value of its arguments arrives as `HostValue::Labeled`, wherever it is; `labels()` (its own), `unlabeled()` (also without the feature, where it is the value itself), `all_labels()` (its own and everything it holds). `as_str`, `as_f64`, `get` and `to_json` don't see through labels: `to_json` of a value that holds a labeled one is `None` |
| Explicit declassification | `HostValue::declassify(pick)`: the labels `pick` chooses taken off the value and all it holds, an error's cause and fields too, in a loop (a deep value can't overflow the stack). A host function the program calls to declassify returns that. For a direct function (`HostFunction::direct`), `HostCtx::labels`, `HostCtx::label` and `HostCtx::unlabel` work on the program's value in place |
| A direct function's view | `HostCtx`'s methods read a labeled value as the value itself (`text`, `bytes`, `keys`, `is_array`, a call of it, a write to it); what `get`, `get_index` and `for_each_own` read from a labeled object carries its labels, as in the program. `Val`'s own methods don't see through labels |
| The decision | `Decision { kind, labels, location, module, detail }`: `location` is the 1-based line and column, as `Call::location` gives it, in the named module `module` (`Session::eval_module`, `HostCtx::eval_module`) or, when that is `None`, the program; `detail` names the built-in for `DecisionKind::Builtin` |
| Ask about derivations too | `Runtime::derivations(pick, hook)`, `pick: Fn(&Label) -> bool`, `hook: Fn(&Derivation) -> Result<Derived, Failure>` (see Derivations) |
| What made a decision's value | `Decision::origin()`: `Origin { op, inputs }`, for a value an allowed derivation made (see Derivations) |

A `Failure` from the hook (`Err`) is thrown where the decision is, as a host function's `Failure` is (`Host.fail`):
the program can catch it, and uncaught it ends the run with its kind and message. A host that must not let the
program's own `try` swallow a refusal answers `Verdict::Abort`.

A runtime without labels refuses a labeled host value (a `TypeError` at the call), so a host can't lose labels it means
the program to keep.

## Derivations

With `Runtime::derivations`, the host is asked about each value an operation derives from labeled ones, when one of
them carries a label `pick` picks: it can let the result carry the labels, give the operation's value itself, or stop
the program there, at the operation rather than where its result next decides something or reaches a host function.

```rust
use psychoscript::{Derivation, Derived, Failure, HostValue};

let runtime = runtime.derivations(
    |l| l.as_str().starts_with("pending:"),
    |d: &Derivation| match d.op {
        // A value known after apply has the type its schema declares, and is never null.
        "typeof" => Ok(Derived::Give(HostValue::from("string"))),
        "===" | "!==" if matches!(d.inputs().get(1), Some(HostValue::Null)) => {
            Ok(Derived::Give(HostValue::Bool(d.op == "!==")))
        }
        // Text around it flows; anything else computed from it is known only after apply.
        "template" | "+" | "JSON.stringify" => Ok(Derived::Allow),
        op => Ok(Derived::Abort(Failure::new("Cut", format!("{op} of a value known after apply")))),
    },
);
```

| The program does | `Derivation::op` | `Derivation::inputs()` |
|---|---|---|
| An operator: arithmetic, a comparison, `!`, `typeof`, `in`, `instanceof`, `delete` | as written: `+`, `===`, `<`, `typeof`; a unary `-`, `+`, `~`, `++` or `--` takes one input | its operands (`delete`: the object and the key) |
| A template literal with text, or with more than one part | `template` | its parts |
| A template's part that isn't text, a unary `+` of text | `String`, `+` | the value |
| `s.length`, `s[i]` of a labeled string (whatever `i` converts from: `s[0n]`, `s[[0]]`), a character a loop, a spread, destructuring or `yield*` takes from one | `get` | the string and the key, or the index of the character |
| A built-in's call, or `new` of one | its name as `Decision::detail` gives it (`Math.min`, `String.prototype.trim`), `new Date` | its receiver and arguments; none for one that ran in steps, calling the program (`map`, a `toJSON`) |

Not a derivation: reading a member of a labeled object (the member carries the object's labels), storing, copying or
iterating a labeled value other than text (`Iterate` decides), a conversion that gives the value back as it is (a
template's part that is text, `+` of a number), and a built-in another built-in calls (the outer one asks, once, for its
result). A fused instruction is its operations one after another, each asked about (`a * b + c`: `*`, then `+`), and a
comparison fused with its jump is a derivation, then a branch on what it gave.

| The hook answers | The program |
|---|---|
| `Derived::Allow` | goes on with the result, which carries the labels, as without the hook |
| `Derived::Give(value)` | goes on with `value` in place of the result, with the labels of a `HostValue::Labeled`, or none: a host that knows what a value will be like answers `typeof x` or `x !== null` where they are asked, and the branches on them, there or later, decide nothing labeled |
| `Derived::Abort(failure)` | ends at the operation, as with `Verdict::Abort` |
| `Err(failure)` | throws it at the operation, where it can catch it |

The hook is asked once the operation has its result (`Derivation::result()`), so an operation that throws on a labeled
operand throws first (Known gaps). `inputs()` and `result()` copy out on demand, without calling the program: a labeled
value as `HostValue::Labeled`, a function as `HostValue::FunctionMarker`, an object as its own enumerable data
properties, a symbol or a bigint as undefined, and what is deeper than `Limits::max_value_depth` (64 at most) as
undefined. One copy-out makes 8 MiB at most, each value counted with its text: a value that shares its parts is copied
in each place it is, so past that what is left is undefined (an array or object has what was copied by then). `pick` is
asked once for each set of labels a run makes, so a derivation without a picked label costs a look-up, and a runtime
without `derivations` nothing. Which labels are picked is the resuming runtime's, as the hook is.

A value an allowed derivation made remembers the operation and what it took: a decision on it, there or later, says
so (`Decision::origin()`, `Origin { op, inputs }`, the inputs as `inputs()` gives them), so a host tells `if (x)` from
`if (x !== null)`, or `const ok = x !== null; ... if (ok)`, without reading the program. It is one step: an input
made by another derivation is its value and labels, not what made it, so a chain of derivations keeps nothing of
the values before it alive. Text keeps where its parts are instead (Labeled parts of text), and a value the host gave
or one no derivation asked about has no origin.

## Labeled parts of text

Text the program joins from labeled and plain text, with `+`, a template literal, `Array.prototype.join` or
`String.prototype.concat`, says where each labeled piece of it is: a host function gets it as a
`HostValue::Labeled` whose `parts()` give each part's range and labels, so a host renders ```${bucket.arn}/*``` as a
part and `/*` without looking for placeholder text in it:

```rust
if let HostValue::Labeled(l) = arg {
    for (text, labels) in l.pieces().unwrap_or_default() {
        match labels {
            Some(labels) => { /* a labeled part: what `labels` stand for */ }
            None => { /* plain text, as the program wrote it */ }
        }
    }
}
```

- A part is a piece the program joined: a labeled string, or a labeled value a template or `+` turned into text. A
  piece that was itself joined from labeled parts is its parts, unless it has labels of its own beyond theirs (read
  through a labeled object): then it is one part. An empty labeled piece is an empty part. Parts are in order and
  apart; text between them is plain.
- Parts carry every label of the text, or it has none: a labeled array's `join`, or a labeled separator nothing was
  joined with, gives text without parts, all its labels on the whole. So does text that would have more than 4,096
  parts (text joined from the same parted piece many times), whatever its length.
- Anything else the program does with such text gives text without parts, which carries all the labels, as before:
  `toUpperCase`, `slice`, `JSON.stringify`, a number made from it. So does a member read that adds labels.
- A decision on text sees its parts too: `Decision::value()` gives the value that decides a `Branch`, `Logical` or
  `Nullish`, so a host can tell a branch on text with plain text around its parts, which is never empty, from one on a
  part alone. A derivation's `inputs()` show them as well.
- Parts are the program's: a host's labeled string has none, and a host function that gives back what it got gives
  it without them.

## What carries labels

A derived value carries the union of the labels of what it was derived from. "Labeled" below means: with the labels of
the operands.

| The program does | Result |
|---|---|
| Arithmetic, `-x`, `++`/`--`, bitwise operators, `**` | labeled |
| `+` with text, template literals, `String(x)`, ```${x}``` | labeled text; joined text says where its labeled parts are (Labeled parts of text) |
| `===`, `!==`, `==`, `<` and the other comparisons, `in`, `instanceof` | labeled boolean |
| `!x`, `typeof x` | labeled |
| `o.k`, `o[i]` with a plain key, `.length` | the member, with the labels of `o` (a member stored labeled keeps its own too) |
| A method call on a labeled value (`s.toUpperCase()`) | the built-in method runs on the value; its result is labeled. A built-in method found through the value's prototype is not itself labeled; an own member of a labeled object is |
| `class D extends C` with `C` labeled | `D` carries `C`'s labels: reading its members carries them, `new D()` asks `Callee`, and its static initializer's `this` is labeled too |
| A constructor's `return` | a labeled object is returned with its labels; a labeled `undefined` or non-object falling back to `this` carries both sets |
| Writing through a labeled object (`o.k = v`) | the write reaches the object; what is stored keeps its own labels |
| Storing a labeled value (in an object, an array, a Map or Set, as a key too, a closure) | kept with its labels |
| An iterator result object that is labeled | its `done` and `value` carry its labels, and reading `done` asks `Iterate` |
| A labeled iterator object returned by `[Symbol.iterator]()` or `[Symbol.asyncIterator]()` | reading its `next` and `return` asks `Callee`, and each value it gives carries its labels |
| Labeled entry pairs in `new Map`, `new WeakMap` and `Object.fromEntries` | the key and value read from the pair carry its labels |
| A labeled `[Symbol.iterator]` or `[Symbol.asyncIterator]` method, or a labeled getter or setter in a property descriptor | called through `Callee`; the descriptor keeps the accessor labeled |
| `delete o.k` through a labeled object, `delete o[k]` with `k` labeled | labeled boolean |
| Destructuring (`const { a } = o`, `const [x, y] = arr`) | each binding labeled |
| Object spread and rest (`{ ...o }`, `{ ...s }` of a labeled string, `const { a, ...rest } = o`) | the object it makes and each copied value labeled, also when nothing is copied |
| `Object.assign` from a labeled source | each copied value labeled |
| `await` of a labeled promise or thenable, `then`, `catch` and `finally` on one | the value or reason, labeled |
| `yield*`, `for await` over a labeled iterable | each value labeled |
| An error whose `name` or `message` is labeled | its text (`String(e)`, `e.stack`, `JSON.stringify`) and the `HostValue::Error` a host gets carry the labels |
| `structuredClone` | the copy keeps the labels of what it copies |
| Program code a built-in calls (a callback of `map`, `forEach`, `sort`, a `toJSON`, `toString`, `valueOf` or getter, a thenable's `then`) | its receiver and arguments carry the labels of the receiver and arguments the built-in took and of what it has read |
| `JSON.stringify` around labeled values, at any depth | labeled text |
| `JSON.parse` of labeled text | a labeled object: what is read from it is labeled |
| `Number(x)`, `parseInt`, `Math.*`, the `String.prototype` and `Number.prototype` methods, `encodeURIComponent`, `Object.keys/values/entries`, `Array.isArray` | labeled |
| `arr.join`, `includes`, `indexOf`, `slice`, `concat`, `flat`, `flatMap`, `at` on a labeled array or one holding labeled values (labeled arrays inside are flattened) | labeled |
| `push`, `unshift`, `fill`, `splice`, `Array.of`, `Promise.resolve` and the other promise functions | store their arguments with their labels |
| `Promise.all`, `allSettled`, `any` and `race` over a labeled iterable | the returned promise is labeled with the input's labels, so `await`, `then`, `catch`, `finally` and the resolved array, value, reason or `AggregateError` carry them; items settle in the same order as unlabeled `Promise` |
| A host function's argument | crosses as `HostValue::Labeled` |
| The program's result | crosses as data without labels once the hook allows it (`DecisionKind::Result`) |

## What asks the hook

A labeled value that decides control flow asks the hook before it does. Allowed, the program goes on with the value
itself; refused, the failure is thrown there.

| The program does | `DecisionKind` |
|---|---|
| `if`, `?:`, a loop test (`while`, `for`, `do`), a `switch` case, a fused comparison and jump | `Branch` |
| A callback's labeled result that decides what `filter` keeps or where `some`, `every` and the `find` methods stop (of an array, a typed array or an iterator), a set-like's labeled `has` answer to a `Set` method, `console.assert`'s condition | `Branch` (`detail` names the built-in) |
| `Iterator.prototype.map`, `filter` and `flatMap` on a labeled iterator | `Iterate` on the receiver; its lazy helper wraps the receiver so every value its callback receives and yields carries the labels |
| `&&`, `\|\|` | `Logical` |
| `??`, `?.`, a default value (`(a = 1) => a`, `const { a = 1 } = o`) | `Nullish` |
| `for-of`, `for-in`, `for await`, `yield*`, a spread (`[...arr]`, `f(...arr)`), a rest element, a callback built-in (`map`, `forEach`, `reduce`, ...) on a labeled array, a typed-array or iterator callback method on a labeled receiver, an iterator result's labeled `done`, `apply` with a labeled argument list or `length` | `Iterate` |
| `Promise.all`/`allSettled`/`any`/`race` given a labeled iterable, `Array.from`/`Array.fromAsync` given any labeled source (iterable, array-like object or primitive), `Map.groupBy` and `Object.groupBy` given a labeled source, a typed array's `from` given a labeled source, `Iterator.prototype.flatMap`'s callback returning a labeled iterable | `Iterate` (a refusal rejects a promise combinator's or `Array.fromAsync`'s promise, or ends the run on `Abort`; the others throw) |
| `o[k]`, `o[k] = v`, `delete o[k]`, `k in o`, `super[k]`, a computed key in a literal or class, an `Object.fromEntries` entry's key, with `k` labeled | `Key` |
| `Map`/`Set`/`WeakMap`/`WeakSet` `get`, `set`, `has`, `delete`, `add`, `getOrInsert` with a labeled key, and a `new Map`/`new WeakMap` entry's labeled key | `MapKey` |
| Calling or `new`-ing a labeled function, `class D extends C` with `C` labeled, `call`/`apply`/`bind` of one, a labeled callback given to a built-in (`map`, `forEach`, `Promise.prototype.then`/`catch`/`finally`, `Promise.try`, `Map`/`WeakMap` `getOrInsertComputed`, `Array.from`/`Array.fromAsync`, `Object`/`Map.groupBy`, typed-array and iterator callback methods, ...), `new Promise`'s labeled executor, a labeled thenable's `then`, a labeled `then` or `toJSON` function | `Callee` |
| `throw` of a labeled value | `Throw` |
| `sort` of labeled values, with a comparator that returns one, or when a sorted object converts to labeled text | `Sort` |
| A built-in with no label semantics given a labeled value, `console.*` with one anywhere in what it writes or in a counter's or timer's label, a labeled callback given to `replace`, `replaceAll`, `JSON.stringify` or `JSON.parse` | `Builtin` (`detail` names it) |
| A built-in that keeps what it is given where its labels can't follow (a `Date`'s setters, `copyWithin`, `splice` and `fill` with a labeled count or index, a global or sticky `RegExp`'s `lastIndex` after `exec`, `test`, `match`, `replace` and the like, a property descriptor's flags, a `TextDecoder`'s options, an array's `length` or a typed array's element through `Object.assign`) converts a labeled value | `Builtin`, once for each set of labels in a call. Allowed, the value is kept without its labels: the host declassified it |
| The program's result holds labeled values | `Result` |
| An uncaught error or rejection, or a warning, is made of labeled values | `Result` (`detail` is `uncaught`); refused, the refusal is what reaches the host instead |

Implicit flows the hook allows are the host's: the VM doesn't keep a label on the program counter, so a value assigned
under an allowed branch is not labeled by it. A host that wants no implicit flow refuses the decision.

## Failing closed

- Every built-in has a class (`label_vm.rs`, `class_of`): what it does with a labeled receiver and arguments. One with
  no class asks the hook (`DecisionKind::Builtin`); allowed, it runs on the values and its result carries all their
  labels. A built-in gets its class when the runtime makes it, from where the realm put it and the name it gave it: a
  program that moves one onto another object (`Math.f = Date.prototype.setTime`) or another name doesn't change what it
  does. A native the run makes as it goes (a promise's resolve function) has no class: it keeps labeled values as they
  are, and fails closed on one it converts.
- A labeled value a built-in meets inside its arguments, through the VM's conversions (to text, a number, a key, a
  comparison, truthiness), labels the built-in's result, in the call or in each step of its native frame. Program code
  the built-in calls runs as the program does, not in the built-in's label mode, with the labels of the receiver and
  arguments the built-in took, and of what it has read so far, on its own.
- A built-in already running when a run's first labeled value appears takes its class from then on; one that read a
  labeled value outside label mode fails when it returns ("This built-in doesn't take a labeled value").
- Outside a built-in, a conversion that meets a labeled value where no instruction expects one doesn't drop it: the
  instruction fails with a located `TypeError` ("... doesn't take a labeled value"). So does a conversion of a labeled
  object that would call the program (getters in a spread), which would see the value without its labels, and a
  conversion a direct host function asks for through `HostCtx`.
- `for await` and an async generator's `yield*` iterate a labeled sync iterable; a labeled async iterable fails.
  `Array.fromAsync` over a labeled sync iterable wraps it lazily (the same labeled iterator `for await` uses) so the
  mapper sees live values labeled; over a labeled array-like object it wraps the indexes lazily, and a labeled
  primitive gives its empty or length-based result labeled. An iterable's `[Symbol.iterator]` is called with its
  value without the value's labels, as `for-of` does, and each yielded value carries the labels.
- An error's labeled object `name` or `message` calls no program code outside a built-in: its text there is empty. A
  host-items object's `delete` hook that answers a labeled value fails.

## Snapshots

Labeled values, where labeled text's parts are, what made a derived value, the run's label sets, its built-ins'
classes and the native frames running in label mode are part of its saved state: they survive `program.suspend()`,
`Session::save`, `to_bytes`/`from_bytes` and resume, and the hooks (host configuration) are the resuming runtime's. A
state saved with labels on (format 8) refuses to resume in a runtime without them. A state saved with labels off has
the format of a build without the feature (4), and the build id (`build_id`) is the same with and without it, so such
a state resumes in either build. Restoring checks what a state says about labels: a labeled value holds no labeled
value and has labels, only a labeled reference names one, labeled text's parts (and a saved host value's) are in order,
apart and inside it, carry its labels and no others, and are no more than a run makes, what made a derived value took
no labeled value, every label set it names exists, a state without labels holds nothing only labels make (a labeled
value, a relabeling reaction or iterator, a frame running in label mode or an `Array.fromAsync` frame), an `Array.fromAsync` frame's stack slots and argument count fit, and no changed built-in is saved twice.

## Rust only

The TypeScript reference has no labels. They are a Rust embedder feature, like `Limits::max_heap_bytes`: no
conformance recording turns them on, and the parity and recording suites run without them. Their tests are
`crates/psychoscript/tests/labels.rs` (`cargo test -p psychoscript --features labels --test labels`, also with
`PSYCHOSCRIPT_ROUNDTRIP=1` and `PSYCHOSCRIPT_GC_STRESS=1`), with the adversarial probes of the first review in
`tests/labels/probes.txt`, each with how its values reach the host.

## Performance

Instructions retired (callgrind) on the 9 standard programs, against `dev`:

| Program | Without the feature | Feature, labels off | Labels on, nothing labeled |
|---|---:|---:|---:|
| numeric-loop | -0.001% | +1.34% | +1.46% |
| closure-recursion | -0.003% | +0.86% | +1.19% |
| array-callbacks | -0.000% | +4.46% | +4.99% |
| promise-fan-out | -0.004% | +0.60% | +1.25% |
| tool-fan-out | -0.011% | +0.80% | +2.54% |
| json-round-trip | -0.000% | +1.51% | +1.56% |
| generator-iteration | -0.003% | +1.02% | +1.37% |
| string-building | -0.022% | +0.70% | +1.13% |
| map-set-ops | -0.001% | +0.50% | +0.78% |

- Without the feature: the same (`scripts/callgrind-gate.sh`, within its +0.1%).
- With the feature: the labeled paths are out of line, behind the type checks the fast paths make already. The most
  is `array-callbacks`, whose built-ins step a native frame per callback.
- With labels on: until a run holds its first labeled value its built-ins run as with labels off; what it costs more
  is giving the built-ins their classes as the run starts, which the shortest programs show.
- A program that derives everything from two labeled host values (`bench/examples/labels_bench.rs`, 20,000 rounds of
  templates, arithmetic, `toUpperCase`, objects and `JSON.stringify`): +55% over the same program with plain values.

`psychoscript-bench --labels` (with its `labels` feature) runs the standard programs with labels on.

## Known gaps

- No program-counter label: implicit flows are only as safe as the hook's refusals (above).
- Some flows a labeled value causes ask nothing yet: a throw it causes (`null[k]`, `o.a.b` with `a` a labeled null,
  `const {} = v`, `JSON.parse` of labeled text that fails, `new Array(n)` or `toFixed(n)` with a labeled `n` out of
  range), a write through a labeled reference (`[a, b].at(i).x = 1`, which changes `a` or `b`), and destructuring past
  a labeled array's end (`const [x, y = d] = arr`, where `y` is `d` and not labeled). The error and whether it is
  thrown, the object written, and the default carry no labels.
- A decision says what made its value (`Decision::origin`) only for a value an allowed derivation of a picked label
  made, one step back.
- Text keeps where its labeled parts are only through `+`, templates, `join` and `concat`: `JSON.stringify` of an
  object holding labeled text, or any other derivation, gives text without parts, and a host can't give text with them.
- A getter's result is not labeled by a labeled key it was read with (`o[k]`, `super[k]`), and `o[k] += 1` (and
  `super[k] += 1`, `super[k]++`) reads the member without the key's labels. A getter read through a labeled object gets
  it as `this`, labeled.
- `Object.getPrototypeOf(Object.getPrototypeOf(d)).constructor` is unlabeled when `new D()` returns an unlabeled `d`: a
  base `lab(class {})` labels the constructor C, not what `C.prototype.constructor` holds. A derived
  `D.prototype.constructor` is labeled.
- Label sets are interned for the life of a run and never collected. They count toward `Limits::max_heap_bytes`, and a
  run past 16 million of them ends as out of memory.
- A built-in the hook allowed to keep a labeled value where its labels can't follow (`Builtin`) keeps it without them:
  allowing it is the host's declassification.
- An async generator's `yield*` over a labeled iterator carries no labels and asks no `Callee` for it.
- The `Map` and `Set` constructors do not ask `MapKey` for every key they store: `new Map` asks when an entry's read
  key is labeled (as the weak constructors do), but `new Set(iterable)` stores a labeled entry without a `MapKey`
  decision.
