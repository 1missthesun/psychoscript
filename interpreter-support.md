# Psychoscript Interpreter Support

This is the checkable support matrix for psychoscript's confined JavaScript interpreter. It tracks the language and
standard-library surface that programs can use today, plus concrete gaps that may be implemented later.

- `[x]` means the feature is implemented at the scope described here.
- `[ ]` means a concrete compatibility gap remains.
- Checked items do not promise complete ECMAScript edge-case parity; known differences are stated explicitly.
- Intentional boundaries are not listed as compatibility work.

Check off items as support lands and add unchecked items for significant gaps. The implementation and tests remain
the ultimate source of truth. Upstream test262 files run verbatim from `test/test262`; a failing file is listed in
`test/test262/skipped.txt` and its gap is an unchecked item here (see `test/test262/README.md`).

## Source and execution model

- [x] JavaScript parsed with the latest syntax accepted by Acorn, then restricted by the interpreter allowlist.
- [x] Optional erasable TypeScript (`{ typescript: true }` on `Runtime.make`, `execute`, `program`, `compile`,
      `parseProgram`, `experimental.session`, and `session.eval`/`session.program`, or `CompileOptions::typescript(true)` /
      `ProgramOptions::typescript(true)` in Rust): type-only syntax (annotations, `interface`, `type`, `as`,
      `satisfies`, `!`, generics, `import type`/`export type`, `declare`, type-only `namespace`, overload
      signatures, and class member modifiers) is erased at compile time; non-erasable syntax with runtime meaning
      (`enum`, `namespace` with values, constructor parameter properties, decorators, `import =`, `export =`, and
      `<T>expr` assertions) fails at compile time with `UnsupportedSyntax` at its line. Snapshots and unloaded
      session islands record `typescript: true` on saved sources so TypeScript runs and sessions suspend, restore,
      and reload cleanly.
- [x] Top-level `await` and `return` through the program's implicit async-function scope.
- [x] Explicit `return`, final top-level expression as a REPL-style result, and `null` when no value is produced.
- [x] The result boundary is `JSON.stringify` plus a short table. The program result crosses as
      what `JSON.stringify` would serialize: `toJSON` is honored, functions and `undefined` properties vanish,
      `undefined` array elements and non-finite numbers become `null`, a cyclic value throws the same `TypeError`,
      and Map, RegExp, and generators serialize as `{}`. A bare `undefined` result is `null`.
      The table, where a value cannot be JSON but what the program meant is clear: a promise is awaited (a rejection
      fails the program), a Set crosses as an array, a URLSearchParams as its query string, an Error as
      `{ name, message, ...own enumerable }`, and own `__proto__` keys are dropped so merging results cannot replace a
      prototype. An ArrayBuffer, typed array or DataView in the result is rejected with a hint to encode it as text. Host function arguments
      cross as copies (see Host functions); a promise or function inside an argument fails the call unless the runtime's
      `translate` option awaits promises or drops, marks or stringifies functions (`functions: "mark"`: `Host.functionMarker` in
      their place, in arguments and in the result, where the host can see but not call them; `functions: "source"`: the
      text `fn.toString()` gives, in arguments only). In-program `JSON.stringify` keeps JS behavior except for the Error form and a
      promise, which is a `TypeError` with an await hint rather than a silent `{}`.
- [x] Live Date, RegExp, Map, Set, URL, URLSearchParams, Headers, ArrayBuffer, DataView, and typed array values inside
      psychoscript.
- [x] Host access only through the globals a host provides with `Runtime.make`.
- [x] No global object by default. The `globalObject` runtime option binds an ordinary object to a name (such as
      `globalThis`); a name no scope declares and no host global, built-in or session binding has reads, `typeof`s and
      assigns its own data properties (`undeclaredAssignment: "create"` adds a missing one). Accessor properties aren't
      reached by bare names. Runs save it with their state; sessions keep it as a `const` binding and adopt a restored
      plain-object binding of the same name. A name an unloaded session global object doesn't have resolves without
      loading it. Snapshots record its name and `undeclaredAssignment`, which a restoring runtime takes or must match.
- [ ] The Rust engine doesn't support `globalObject` yet: `Runtime::global_object` panics.
- [x] Imports of globals by Node module name: `import x from "m"`, `import { a, b as c } from "m"`,
      `import * as m from "m"`, `import "m"`, `require("m")`, and `await import("m")`, with `node:fs` naming the
      same module as `fs` and `fs/promises`, `url`, `util`, and `buffer` mapped to their globals. Imports load before
      the program runs; a default import binds the module itself and the namespace adds it as `default`, the way
      Node presents a CommonJS module. Anything else throws, and `import()` of it rejects. `export` is a parse error,
      and an import below the top level throws.
- [x] Cooperative timeout, output bounding, and unrestricted host-call concurrency.
- [x] `limits.maxValueDepth` (256 by default, 1 to 256): how deep a value may nest where it crosses between the program
      and the host, in either direction, and where `JSON.stringify` copies it. Deeper fails with a `TypeError` naming
      where (`Argument 1 to f`), a `RangeError` for the result and `JSON.stringify`. The walk a result takes when it
      holds a promise or a program `toJSON` (and `JSON.stringify` with a replacer) allows the larger of the limit and
      100. A saved run keeps its depth, and the host's data at any depth (metadata, durable data, a result the program
      has yet to take, which meets the limit when it does).
- [x] The timeout fires between interpreter steps, so one built-in is bounded in what it may build: strings up to
      2^24 characters (`repeat`, `pad*`, `concat`, `join`, `+`, template literals, `JSON.stringify`, an array's text,
      `console` messages), arrays up to
      10,000,000 elements (`Array(n)`, `length =`, `Array.from`, `split`, `matchAll`, `concat`, `flat`; below the JS
      maximum of 2^32 - 1), and 10,000 pending promises at once. Exceeding one throws a `RangeError`. A single regular
      expression match can still run long on a pathological pattern; the host regex engine has no interrupt hook.
- [x] A trailing comma after a rest parameter is a syntax error, with or without `"use strict"`.
- [x] A program that begins with `"use strict"` rejects `yield` as an identifier and duplicate parameter names at
      parse time. Without it, `yield` is an ordinary binding.
- [x] Duplicate parameter names in non-strict code bind the last parameter, as in JS (`function f(a, a)` called
      with `(1, 2)` sees `a === 2`).

## Values and literals

- [x] `null`, `undefined`, booleans, finite and non-finite numbers, and strings.
- [x] Array literals, including holes and spread from arrays, strings, Maps, Sets, URLSearchParams, Headers, custom
      synchronous iterators, and synchronous generators.
- [x] Object literals with shorthand, computed string/number keys, and spread following ToObject: data objects and
      arrays copy own enumerable keys, strings copy index keys, and other values contribute nothing.
- [x] Template literals with interpolation.
- [x] Tagged templates: a tag applied to a template literal is called as `tag(strings, ...values)`, with the tag read
      like a callee so a member tag keeps its receiver. `strings` is an array of the cooked text with a read-only `raw`
      array of the source text; an invalid escape such as `\unicode` cooks to `undefined`. Host tags receive both
      arrays too. One template object per site, as in JS, but it is not frozen: `strings[0] = "x"` succeeds here where JS throws.
- [x] Regular-expression literals.
- [x] `NaN` and `Infinity` globals.
- [x] BigInt literals (`1n`, `0xffn`, `1_000n`, and as property names in object literals, classes and patterns),
      with arithmetic inside the program; see [BigInt](#bigint). A BigInt cannot cross to the host.
- [ ] Arbitrary Symbol primitive values and symbol-keyed properties. Four well-known symbols exist:
      `Symbol.iterator` and `Symbol.asyncIterator` for the iterator protocols, `Symbol.toPrimitive` (consulted by
      every ToPrimitive that runs program code, before `valueOf`/`toString`), and `Symbol.toStringTag` (read by
      `Object.prototype.toString`). They have `description` (`"Symbol.iterator"`), `toString`
      (`"Symbol(Symbol.iterator)"`), `valueOf`, and `Symbol.prototype`.
- [x] Getter and setter definitions in object literals (`get x() {}`, `set x(v) {}`, computed and symbol keys), named
      `get x` / `set x`. Every read and write honours program accessors: member and computed reads, method calls,
      destructuring, `=`, compound and logical assignment, `++`/`--`, inherited setters (with a primitive as `this`
      through a wrapper prototype), and `instanceof`'s `prototype`. Spread, rest, `Object.assign`, `entries` and
      `values` call getters in key order (and `assign` runs the target's setters); `JSON.stringify`, `structuredClone`
      and the program's result call getters and leave setter-only properties out; the iterator protocol's `next`,
      `done`, `value`, `return` and `[Symbol.iterator]` may be getters. `console.log` and `console.table` never call
      them and show `[Getter]`, `[Setter]` or `[Getter/Setter]`; `Object.keys`, `for...in`, `in` and
      `hasOwnProperty` never call them either. A suspended run resumes inside a getter or setter.
- [x] Getters and setters in classes, instance and static, inherited through `extends` and reachable with `super`.
- [ ] `__defineGetter__` and friends.
- [ ] Built-ins that read program getters ahead (`Array.from` on an array-like, `apply`, `structuredClone`,
      `String.raw`, `Buffer.from`, `TextDecoder` options, `Headers`/`URLSearchParams` records, `new Error`'s
      `cause`, `defineProperties`, host arguments) call each getter once per receiver and key per call, in rounds:
      a value reached twice in one call reuses the first read, and the order across rounds can differ from JS's
      interleaving. `Array.from` on an iterable reads a `[Symbol.iterator]` getter twice.

## Bindings and destructuring

- [x] `const`, `let`, and `var` declarations.
- [x] Object and array destructuring in declarations, parameters, assignment expressions, and `for...of` bindings.
- [x] Nested patterns, defaults, elisions, and rest elements.
- [x] Assignment to identifiers, plain-object fields, non-negative integer array indexes, and writable URL
      fields. `o.x = v` evaluates `v` before checking `o`, so `null.x = f()` calls `f` and then throws.
- [x] Direct function declarations are hoisted in program and block statement lists.
- [x] Parameter defaults observe a temporal dead zone for later parameters.
- [x] `var` is function-scoped and hoisted: names declared anywhere in a function or program body, including loop
      heads, blocks, `switch` cases, and `try`/`catch`, read as `undefined` before their statement runs; redeclaration
      assigns the one binding; a same-named parameter keeps its argument; closures in parameter defaults see outer
      names rather than body `var`s.
- [x] Predeclare `let` and `const` bindings in every lexical scope, including program/block bodies, switch bodies, and
      loop headers, so reads before initialization and self- or cross-referential initializers observe the JavaScript
      temporal dead zone.
- [x] Function declarations are hoisted across all cases of a `switch`, like any other statement list.
- [x] Computed object destructuring keys such as `const { [field]: value } = record`.
- [x] Object destructuring from arrays, such as `const { length } = values`.
- [x] Array binding and assignment destructuring from strings, Maps, Sets, URLSearchParams, custom synchronous
      iterators, and synchronous generators, including stepwise elisions/rest and `IteratorClose` on early completion
      or binding/default failure.
- [x] Object destructuring from primitives follows ToObject: `const { length } = "abc"` is `3`, `const { toFixed } = 1`
      finds the built-in, `const {} = 1` is a no-op, and a rest element copies a string's indexes (`{ 1: "y", 2: "z" }`).
      Only `null` and `undefined` sources throw (`Cannot destructure null as it is null.`).
- [x] Destructuring reads through the prototype chain like member access: `const { constructor } = error` and
      `const { slice } = values` find the inherited built-in.
- [x] Any assignment target as a `for...in` head, like `for...of`: `for (x.y in obj)`, `for (a[i++] in obj)`, and
      destructuring patterns.

## Statements and control flow

- [x] Blocks and empty statements.
- [x] `if`/`else` and conditional expressions.
- [x] `switch`, including default clauses and fallthrough.
- [x] `for`, `while`, and `do...while`.
- [x] `for...of` over arrays, strings, Maps, Sets, URLSearchParams, Headers, typed arrays, built-in iterators, custom
      synchronous iterators, and confined synchronous generators. Abrupt completion invokes the iterator's optional `return()`.
- [x] `for...in` over own keys of plain objects, arrays, strings, and host namespaces. `null`, `undefined`, and other
      non-objects iterate nothing. An un-awaited promise throws rather than iterating.
- [x] `for...in` over inherited enumerable keys (`Object.create(proto)`): own keys first, then each prototype's, skipping
      keys a nearer level already has, even as a non-enumerable property.
- [ ] `for...in` skipping keys deleted during the loop.
- [x] Unlabeled `break` and `continue`.
- [x] `try`, `catch`, optional catch bindings, and `finally`.
- [x] `throw` with arbitrary values.
- [x] Labeled statements, labeled `break`, and labeled `continue`.
- [x] `for await...of` over the supported synchronous collections and custom iterator objects using
      `Symbol.asyncIterator` or the `Symbol.iterator` fallback. Each iterator step is sequential, yielded promises and
      plain values from synchronous collections and sync iterators are awaited before binding, and abrupt loop
      completion invokes the iterator's optional `return()`. Custom async iterators control their yielded values, as in
      JavaScript; only their `next()` results are awaited. Confined sync and async generators are iterable here.

## Functions and callbacks

- [x] Function declarations, function expressions, and arrow functions.
- [x] Synchronous and `async` functions. A line break between `function` and the name is allowed, as in JavaScript;
      a line break between `async` and `function` is not an async function.
- [x] Closures, recursion, default parameters, rest parameters, and destructured parameters.
- [x] A call depth limit of 10000: deeper nesting throws a catchable `RangeError: Maximum call stack size exceeded`
      at the overflowing call instead of running until the timeout. Callbacks invoked by built-ins count below the
      call that invoked the built-in, and a resumed `await` starts from depth 0 as in JS, so long async chains such
      as recursive pagination are unaffected.
- [x] Expression and block function bodies.
- [x] User callbacks for the supported Array, Map, Set, URLSearchParams, sort, string-replacement, `Array.from`, and
      `Array.fromAsync` mapper APIs, with one shared acceptance rule everywhere including promise reactions.
- [x] `map`, `filter`, `forEach`, `reduce`, `reduceRight`, `some`, `every`, the `find` methods, `flatMap`, `sort` with a
      comparator, `Array.from` of an array with a mapper, and Map and Set `forEach` step through their elements in the
      interpreter itself rather than in bytecode. Each callback still runs as an ordinary call, metered and stoppable
      like any other, so a run can time out, wait for the host, or be suspended and resumed in the middle of one of
      them; a resumed loop's saved position is checked, and a malformed one rejects with a `SnapshotError`.
- [x] `Boolean`, `Number`, `String`, `parseInt`, `parseFloat`, `isFinite`, `isNaN`, and URI helpers as callbacks.
- [x] Built-in method references as callbacks, such as `values.map(Math.abs)`, `records.map(JSON.stringify)`,
      `items.forEach(console.log)`, and `Promise.resolve(-1).then(Math.abs)`. Extra callback arguments a built-in
      does not consume are ignored, like JS, and consumed arguments coerce, like JS (`"3.7".replace(/\d\.\d/,
Math.floor)` is `"3"`). A detached method loses its receiver, as in JS: `values.filter("abc".includes)` is a `TypeError`
      because `includes` is called without a string `this`.
- [x] Constructors work as callbacks with JS call semantics: `Error` types construct (`messages.map(Error)`),
      and new-requiring constructors (`Map`, `Set`, `URL`, `URLSearchParams`, `Headers`, `Promise`) throw a `TypeError`,
      like JS.
- [x] Host functions and detached `Promise` statics are rejected as callbacks with a hint to wrap them in an
      arrow function.
- [x] Promise-returning string replacers are coerced synchronously to `"[object Promise]"`, like JavaScript; they are
      not automatically awaited.
- [x] `this` in non-arrow functions is the call's receiver: `obj.m()` and `obj["m"]()` see `obj`, a bare or detached
      call (`f()`, `const m = obj.m; m()`, `(0, obj.m)()`) sees `undefined`, as in strict JS. Arrows read the enclosing
      function's `this`. Program code has no receiver, so top-level `this` is `undefined`, as in a module.
- [x] `arguments` in non-arrow functions: an unmapped ordinary object with the call's arguments as indexed
      properties and a hidden `length`; iterable, so spread, `for...of`, and `Array.from` work. It is not an Array
      (`JSON.stringify` gives `{"0":1}`, `String` gives `[object Arguments]`). A parameter named `arguments` shadows
      it; arrows read the enclosing function's; it is only created for functions whose body mentions it. `callee`
      and `caller` are absent rather than poisoned.
- [ ] Array methods on `arguments` and other array-likes (`Array.prototype.slice.call(arguments, 1)`); use
      `[...arguments]` or a rest parameter meanwhile.
- [x] `Function.prototype.call`, `apply`, and `bind` on program functions and built-ins:
      `Array.prototype.push.call(arr, 1)`, `Math.max.apply(null, values)`, `fn.bind(obj, first)`. `apply` accepts an
      array, an array-like object (its `length` clamped and capped like `Array.from`), or `null`/`undefined`. A
      bound function is named `bound f`, has its remaining `length`, and is not constructible.
- [x] `Function.prototype.toString` gives a program function's source text as written: an arrow or `function` as is,
      a method or accessor from its name (`get g() {}`, `async *gen() {}`, without a class element's `static`), and
      a class its whole `class … {}`. The text survives a suspend and resume. Built-in, bound and host functions give
      `function name() { [native code] }`. `String(fn)` and `` `${fn}` `` give the same text.
- [x] `JSON.parse` revivers and `JSON.stringify` function replacers see the holder object as `this`. A reviver's third
      argument is `{ source }` for a primitive it has not changed (`JSON.parse("1.0", (k, v, c) => c.source)` is
      `"1.0"`) and `{}` otherwise.
- [x] The optional `thisArg` of the Array, Uint8Array, and `Array.from` callback methods and of Map, Set,
      URLSearchParams, and Headers `forEach` is the callback's `this`: `[1, 2].forEach(function () { this.n++ }, c)`
      increments `c.n` twice. Arrows ignore it, as in JS; `reduce`/`reduceRight` take an initial value instead.
- [x] Classes: declarations and expressions, constructors, instance and static methods, fields, getters and setters,
      `extends` (including built-ins such as `Error`), `super` calls and property access, and `instanceof`.
- [ ] Private members (`#x`) and static blocks: both are syntax errors with a hint.
- [ ] `new` on plain functions: only classes (and host functions marked `constructible`) can be constructed.
- [x] Functions are objects: they hold own properties (`fn.count = 1`), enumerate them, and expose read-only `name`
      and `length`. Names follow JavaScript's NamedEvaluation: declarations, named expressions, bindings,
      assignments, object literal keys, and destructuring or parameter defaults.
- [x] Built-in functions are objects too, with `name` and `length` (`Math.max.length === 2`,
      `Array.prototype.push.name === "push"`).
- [x] A named function expression's name is bound read-only inside its own body; assigning to it throws a
      `TypeError`, as in strict mode.
- [x] Redeclaring a function in the same scope, or alongside a `var`, is allowed: the last declaration wins.
- [x] Generator functions have their own `prototype` (inheriting the shared generator prototype), so
      `g() instanceof g` holds. Plain functions have none, since they cannot construct.
- [x] `GeneratorFunction.prototype`, `AsyncGeneratorFunction.prototype`, and `AsyncFunction.prototype`: generator,
      async generator, and async functions (arrows included) inherit from these non-callable objects, which inherit
      `Function.prototype`; the generator ones link to the shared generator prototypes through `prototype` and
      `constructor`. A generator whose `prototype` was replaced by a non-object creates from the shared one.
- [x] Generator and async generator functions bind parameters (defaults, destructuring) at the call and defer only the
      body to the first `next()`, so a bad argument throws synchronously from the call site, as in JS.
- [x] Synchronous and async generator declarations/expressions, `yield`, and `yield*`, including lazy bodies,
      `next(value)`, `return(value)`, `throw(value)`, exhaustion, promise adoption, async request ordering,
      `try`/`catch`/`finally`, and sync/async iterator symbols. Async `yield*` awaits values while adapting a sync
      iterator but preserves values supplied by a manually implemented async iterator. Generator values are opaque
      runtime references.
- [x] Synchronous generators and custom synchronous iterators are consumed stepwise by array/argument spread, array
      destructuring, `Array.from`, Map/Set/URLSearchParams construction, `Object.fromEntries`, Object/Map `groupBy`,
      Promise combinators, `AggregateError`, and `Math.sumPrecise`. Mapper/grouping callbacks interleave with iterator
      steps; synchronous consumers preserve yielded promise objects rather than awaiting them. Async generators are
      rejected by every synchronous consumer.
- [x] Replacing `Array.prototype[Symbol.iterator]`, the built-in iterators' `next` (assignment, `defineProperty`, an
      accessor or `delete`), or giving an array its own `[Symbol.iterator]`, is honoured by every consumer above and
      by `for...of` and `yield*`: from then on, for the rest of the run (across suspend and resume), arrays are
      iterated through the iterator protocol instead of directly.
- [x] Synchronous iterator acquisition and result validation follow `IteratorClose` boundaries: consumer errors and
      intentional early stops invoke `return()`, acquisition/`next()` failures do not, and an original consumer error
      wins over a cleanup failure. A generator's `return()` is an intentional stop, so a `return()` that throws or
      yields a non-object surfaces from it as a `TypeError`. Async iterator consumption remains limited to `for await...of`, async `yield*`, and `Array.fromAsync`.
- [x] Portable generator protocol coverage is adapted from pinned Test262 cases for suspended-start, suspended-yield,
      and completed states; sync and async `next`/`return`/`throw`; finally yields and completion overrides; rejected
      yielded promises; mixed async request queues; sync and async `yield*` forwarding; malformed methods/results;
      and declaration, expression, and object-method forms with closure and parameter behavior. The adapted suite
      deliberately skips Test262 variants whose observation mechanism requires unsupported getter definitions,
      proxies, prototype inspection or mutation, or arbitrary symbols. It also skips tests
      asserting exact promise reaction-turn counts beyond the observable ordering guarantee documented below. These
      are interpreter-surface boundaries, not claims that the corresponding full Test262 families pass unchanged.

## Expressions and operators

- [x] Property access with dot or computed bracket syntax.
- [x] Optional property access and optional calls.
- [x] Function and host calls and spread arguments.
- [x] Sequence expressions (the comma operator).
- [x] `await` for psychoscript promises and callable thenables; a plain value passes through unchanged, though every
      `await` still defers its continuation one reaction turn.
- [x] `new` for Array, Object, Error types, Date, RegExp, Map, Set, URL, URLSearchParams, Headers, and Promise. `new`
      on any other value throws a catchable `TypeError` naming the callee: other built-in functions such as `Number`
      say `new` is unsupported and point at the plain call, user-defined functions report the constructor gap below,
      and non-callable values are not constructors. Error constructors take the ES2022 options object, so
      `new Error(message, { cause })` installs a non-enumerable `cause` when the option is present. `Error.isError`
      is true for every Error value.
- [x] Arithmetic operators: `+`, `-`, `*`, `/`, `%`, and `**`.
- [x] Equality and ordering: `==`, `!=`, `===`, `!==`, `<`, `<=`, `>`, and `>=`.
- [x] Bitwise operators: `&`, `|`, `^`, `~`, `<<`, `>>`, and `>>>`.
- [x] Logical operators: `&&`, `||`, `??`, and `!`, with short-circuiting.
- [x] Unary `+`, unary `-`, `void`, `typeof`, `instanceof` (through the constructor's `prototype`, so
      `[] instanceof Object` holds), and `in` across the prototype chain.
- [x] Prefix and postfix `++` and `--`.
- [x] Plain, arithmetic, bitwise, and logical assignment operators.
- [x] Property deletion on plain data objects and arrays, including computed and optional forms; deleting an array index
      creates a hole without changing its length. Deleting a non-configurable property (`length`) or
      assigning a read-only one (`Math.PI`, `fn.name`) throws a `TypeError`, as in strict mode. `delete` of a
      non-reference (`delete 0`, `delete f()`) evaluates the operand and is `true`; `delete x` on a variable throws.
- [x] Coercion helpers and template interpolation accept functions and namespaces: `String(fn)` and `${fn}` give
      the same text as `fn.toString()` (a program-installed `fn.toString` is not called), `isNaN(fn)` is `true`.
- [x] `==` and `!=` follow IsLooselyEqual: objects (including functions and host references) compare by identity, a
      nullish operand never coerces the other side, and a data object facing a primitive converts through its own
      `valueOf`/`toString` (default hint) (`fn == null` is `false`, `fn == fn` is `true`, `[1] == 1` and `[1, 2] == "1,2"` are `true`).
      `switch` matches cases with `===`, so `switch (fn) { case fn: }` selects, and `Object.is` compares any two
      values. Operators inspect only their direct operands, so `rows == null` on a large array costs the same as
      `rows === null`, and an object merely holding a function inside (`[fn] + ""`, `-[fn]`) coerces like any other
      data object (`[fn] + ""` is the function's text, `-[fn]` is `NaN`).
- [ ] Coercing a function, promise, generator, or host reference itself: `fn + ""`, `-fn`, `fn++`, and `fn == 1`
      throw `TypeError: Binary operators require data values.` (or the unary/update form) where JavaScript would use
      the source text or `NaN`.
- [x] ToPrimitive on program objects: `+ - * / % **`, the relational and bitwise operators, unary `+ - ~`, `++`/`--`,
      compound assignment, `${x}`, `Number`/`String`/`isNaN`/`isFinite`, `parseInt`/`parseFloat` (text and radix),
      `Math.*` arguments, `Error(message)`, and `Array.prototype.join`/`toString` elements call the object's own
      `valueOf`/`toString` in spec order (both operands left then right, `+` with the default hint) and surface their
      throws: `{ valueOf() { return 7 } } * 2` is `14`, `` `${{ toString() { return "x" } }}` `` is `"x"`, and
      `[1, 2]` with `arr.toString = () => "x"` makes `arr + ""` `"x"`. Dates keep their `Symbol.toPrimitive`
      behavior (`date + 1` concatenates, `date - date` subtracts).
- [x] String and Number method arguments convert through ToPrimitive in spec order, receiver first: search strings,
      separators, fills, and replacements with the string hint, indexes, counts, digits, and radixes with the number
      hint (`"abc".indexOf({ toString() { return "b" } })` is `1`, `(255).toString({ valueOf() { return 16 } })` is
      `"ff"`, `String.prototype.trim.call({ toString() { return " a " } })` is `"a"`). Only consumed positions
      convert; a RegExp pattern is used as is, and `includes`/`startsWith`/`endsWith` reject one before converting.
- [ ] ToPrimitive elsewhere: `Error.prototype.toString` on an object `message` and numeric arguments of the Array
      and typed array methods (`at`, `indexOf` start, `slice`) still use the built-in form (`NaN`, `"[object Object]"`) and
      ignore own methods.
- [x] Property keys follow ToPropertyKey: `x[null]` and `x[true]` become string keys, and a data object key
      converts through its own `toString`/`valueOf` (string hint) exactly once per access, in reads, writes,
      compound assignment, `++`, `delete`, `in`, object literals, and destructuring:
      `o[{ toString() { return "id" } }] += 1` updates `o.id`. A nullish base throws before the key converts, as
      in JS. Opaque values (functions, promises, host references) keep their built-in string form.

## Promises and host calls

- [x] Host calls start eagerly and return supervised, run-once psychoscript promises.
- [x] Direct `await`, repeated awaits, and recursive thenable assimilation when a promise or thenable is returned from
      a function/program.
- [x] `Promise.resolve` and `Promise.reject`.
- [x] `Promise.all`, `Promise.allSettled`, `Promise.race`, and `Promise.any` over finite collections, custom synchronous
      iterators, and synchronous generators containing promises and plain values.
- [x] `Promise.all` preserves result order and rejects on the first observed failure without cancelling siblings.
- [x] `Promise.allSettled` returns plain fulfilled/rejected outcome records.
- [x] `Promise.race` settles from the first result without cancelling losers at settlement time.
- [x] Real promise values from `Promise.all`, `Promise.allSettled`, and `Promise.race`; separately constructed
      combinator batches overlap as in normal JavaScript.
- [x] Promise chaining with `.then`, `.catch`, and `.finally`: handlers run deferred in attach order, returned
      promises are adopted, handler throws reject the derived promise, `.finally` preserves the original settlement
      unless its cleanup fails, and direct self-resolution rejects with a `TypeError`.
- [x] Every `await` (including of plain values and already-settled promises) defers its continuation one reaction
      turn, so concurrent async functions interleave at await points as in JavaScript.
- [x] Each job runs to completion: code between two awaits, and an async function's body up to its first await,
      finishes before another job runs, even when the scheduler preempts a long job. Async host calls still run
      concurrently.
- [x] Combinators settle one reaction turn after their deciding member (V8-observable ordering): reactions already
      attached to members run first, and an aggregate cannot beat a plain value settling in the same turn into a
      `Promise.race`. Exact microtask-count parity beyond this observable ordering is not a documented guarantee.
- [x] All still-pending work (race losers, fail-fast `Promise.all` stragglers, and un-awaited calls alike) is
      interrupted when the program returns; rejections that settled un-awaited become `Success.warnings`
      diagnostics. A combinator abandoned inside its final settlement turn counts as pending and is interrupted
      without a warning.
- [x] `try`/`catch` can handle awaited host and promise failures.
- [x] `Promise.any`: first fulfillment wins; all-rejected rejects with an `AggregateError` whose `errors` array holds
      the catch-normalized reasons in input order, and empty input rejects with an empty `AggregateError`.
- [x] `new Promise((resolve, reject) => ...)`: the executor runs synchronously and receives first-class resolve/reject
      callables that settle the promise exactly once (they may escape the executor and settle later); an executor
      throw rejects unless the promise already settled, resolving with a promise or callable thenable adopts it, and
      resolving with the promise itself rejects with a `TypeError`. Resolver callables work anywhere callbacks are
      accepted, including `.then`/`.catch` handlers and collection callbacks, and vanish at the data boundary like
      any function. Any callable that callback sites accept, bound functions included, works as an executor.
- [x] `Promise.withResolvers()`: the same promise and resolver callables as the constructor, as a `{ promise, resolve,
reject }` object. The resolvers are anonymous (`name` is `""`) with `length` 1, as every resolving function is.
- [x] `Promise.try(fn, ...args)`: calls `fn` synchronously; a throw rejects, a return fulfils, and a returned promise or
      thenable is adopted. A non-function `fn` returns a promise rejected with a `TypeError`.
- [x] Recursive assimilation of objects with an own callable `then` field across `Promise.resolve`, combinators,
      constructors, reactions, `finally`, `await`, and async returns. Thenable methods run deferred, receive
      first-call-wins resolve/reject functions, and ignore throws after settlement. Inherited and accessor `then`
      fields are supported; an accessor `then` is read in a job of its own, one microtask after JS would read it.

## Objects and properties

- [x] Own-field reads and writes on plain data objects.
- [x] `new` dispatches on the evaluated constructor value, so aliases (`const D = Date; new D()`), constructors held in
      objects, and constructors passed as arguments work, while a shadowed name (`const Date = 5; new Date()`) does
      not construct. The arguments are evaluated before the callee is checked, so `new x(x = Date)` with `x = 1`
      throws its `TypeError` after the assignment.
- [x] `Object()` and `new Object()` return `{}` for nullish arguments and pass objects through unchanged;
      primitive wrapper objects (`Object(1)`) are rejected explicitly.
- [x] Computed property names and object spread. Any value works as a key (ToPropertyKey): strings, numbers, and the
      well-known symbols as themselves, data objects through their own `toString` (`o[[1, 2]]` is `o["1,2"]`), and
      everything else as its string form (`o[null]` is `o["null"]`), in reads, writes, literals, `in`, and
      destructuring.
- [x] `Object.keys`, `Object.values`, `Object.entries`, `Object.hasOwn`, `Object.assign`, and `Object.fromEntries`, with
      synchronous iterator support for `fromEntries` (each entry must be an object; its value can be anything,
      functions and promises included). Sources follow ToObject: strings enumerate by UTF-16 code unit index, other primitives and
      wrappers contribute nothing, and `null`/`undefined` throw. `Object.hasOwn`, `hasOwnProperty` and
      `propertyIsEnumerable` convert an object key with ToPropertyKey (its `toString`), and the prototype methods
      accept primitive receivers (`Object.prototype.hasOwnProperty.call("abc", "0")` is `true`). `Object.assign`
      accepts array targets for index keys only; a primitive target is a `TypeError` rather than a boxed object.
- [x] `Object.keys` over arrays and host namespaces.
- [x] Object identity is preserved by in-psychoscript Object helpers.
- [x] Every value has a real prototype chain, as made, for each run: `Object.prototype`, `Array.prototype`,
      `String.prototype`, `Error.prototype` → `TypeError.prototype`, and so on hold the built-in methods as
      non-enumerable properties, and each constructor's `prototype` points at it (`[].constructor === Array`,
      `Object.getPrototypeOf([]) === Array.prototype`). Programs may read and even overwrite these prototypes; the
      change is confined to that run (a run only starts from an earlier run's built-ins when that run changed none of
      them; see `reuse` in the README). `__proto__` is an ordinary own data key, so `o.__proto__ = x` never changes the
      chain, and `Object.groupBy` results have no prototype at all, as in JS.
- [x] `Object.getPrototypeOf`: the prototype of an object, or the built-in prototype for a string, number, or boolean
      (`Object.getPrototypeOf("a") === String.prototype`), and `Symbol.prototype` for a symbol; `null` and
      `undefined` throw a `TypeError`.
- [x] `Object.create(proto)` with an object or `null` prototype; any other prototype is a `TypeError`
      (`Object prototype may only be an Object or null`). Inherited reads, `in`, `hasOwnProperty`, own-only
      `Object.keys`, and `for...in` follow the chain as in JS. A second `properties`
      argument defines properties from descriptors, as `Object.defineProperties` does.
- [x] `Object.defineProperty`, `defineProperties`, `getOwnPropertyDescriptor(s)`, `getOwnPropertyNames` and
      `getOwnPropertySymbols` (only the two confined symbols can appear), with the
      spec's validation (non-configurable and non-writable rules, `SameValue`, extensibility) and descriptor objects
      read through getters and the prototype chain. Built-in accessors (`Map.prototype.size`, `URL.prototype.href`, …)
      show as callable functions and can be redefined, one half at a time.
- [ ] Array elements share one set of attributes, so `defineProperty` on an index takes only the array's own
      attributes (new elements must say `writable`, `enumerable` and `configurable` true), never an accessor, and an
      array's `length` can't be made read-only on its own (use `Object.freeze`).
- [x] `Object.freeze`, `Object.seal`, and `Object.preventExtensions`, with `isFrozen`, `isSealed`, and `isExtensible`.
      Each returns its argument and passes primitives through (`Object.freeze(1) === 1`, `Object.isFrozen(1)`).
      Programs run as strict code, so violations throw `TypeError`: `Cannot assign to read only property 'a'`,
      `Cannot add property b, object is not extensible`, and `Cannot delete property 'a'`. Arrays enforce the same
      rules for index writes, `length`, and the mutating methods (`Object.freeze([1]).push(2)` throws; a sealed array's
      `pop()` throws; a non-extensible array's `pop()`, `sort()`, and `splice(0, 1, x)` work). The mutating methods are
      checked once up front, so a `fill` or `sort` that would land on a hole of a non-extensible array succeeds here
      where JS throws. Maps, Sets, and Dates freeze their properties only, not their contents, as in JS.
      `Object.freeze(new Uint8Array(1))` and `seal` throw `TypeError` like JS (`preventExtensions` and empty typed
      arrays are fine). Functions are objects and freeze like any other value.
- [x] Circular references are rejected when created (`o.self = o`, `array.push(array)`), not at serialization as in JS.
- [x] `Object.is` for supported data values.
- [x] `Object.groupBy` over finite collections and custom synchronous iterators/generators, with string-key coercion
      and plain-object results.
- [x] `Object.prototype` methods on values: `toString` (`"[object Array]"`, `"[object Map]"`, `"[object Promise]"`, and so
      on for every built-in kind, including `"[object Math]"`, `"[object JSON]"`, `"[object Crypto]"`,
      `"[object TextEncoder]"`, `"[object Symbol]"` and `"[object AsyncFunction]"`, as JS reports through
      `Symbol.toStringTag`; an own or inherited string `[Symbol.toStringTag]` replaces the kind), `toLocaleString`
      (calls the value's `toString`, as in JS), `valueOf`, `hasOwnProperty`, `isPrototypeOf`, and `propertyIsEnumerable`.

## Arrays

- [x] The `Array` constructor with or without `new`: `Array(a, b)` collects arguments and `Array(n)` creates a sparse
      array of that length; invalid lengths throw `RangeError`. Iteration, spread, join, `flatMap`, and JSON handle
      holes like JavaScript, and host results normalize holes to `null`.
- [x] Static methods: `Array.isArray`, `Array.of`, and `Array.from`, including the `Array.from` mapper form with
      `(value, index)` arguments and stepwise synchronous iterator consumption.
- [x] Iteration/transformation: `map`, `filter`, `flatMap`, and `forEach`.
- [x] Searching/tests: `find`, `findIndex`, `findLast`, `findLastIndex`, `some`, `every`, `includes`, `indexOf`, and
      `lastIndexOf`. An explicit `undefined` fromIndex counts as present: `[1, 2, 1].lastIndexOf(1, undefined)` is `0`
      while `lastIndexOf(1)` is `2`.
- [x] Aggregation: `reduce` and `reduceRight`.
- [x] Ordering: `sort`, `toSorted`, `reverse`, and `toReversed`.
- [x] A default `sort` or `toSorted` over numbers and BigInts only is numeric: `[10, 9, 1].sort()` is `[1, 9, 10]`
      and `[10n, 9, 1n].sort()` is `[1n, 9, 10n]`, with `NaN` after the other values and `-0`, `0` and `0n` equal. A
      deliberate difference from JavaScript, which gives `[1, 10, 9]` and `[1n, 10n, 9]`. Any other mix of elements
      keeps the string order.
- [x] A default `sort` or `toSorted` over arrays, Dates, RegExps, URLs, URLSearchParams, Uint8Arrays, Buffers or
      Errors sorts by their strings, as `String` gives them (`Object.entries(o).sort()` sorts by key). One that would
      compare any other object (a plain object, a class instance, a Map, a function) throws a `TypeError` asking for
      a comparator; JavaScript would sort those by their strings, usually all `"[object Object]"`.
- [x] Access/copying: `at`, `slice`, `concat`, `flat`, `with`, `join`, and `toLocaleString` (each element's
      `toLocaleString` with the same locales and options, holes and nullish elements as empty strings).
- [x] Mutation: `push`, `pop`, `shift`, `unshift`, `splice`, `fill`, and `copyWithin`.
- [x] `keys`, `values`, `entries`, and `[Symbol.iterator]` (the same function as `values`) return live iterator objects
      with `next()` and `[Symbol.iterator]`, as in JS. Iterator objects are opaque references: they print as
      `[opaque reference]`, serialize to `{}`, and cannot be passed to host functions. Every built-in collection iterator
      shares one prototype, where JavaScript gives each collection its own; `Object.getPrototypeOf` shows the
      difference. `Object.prototype.toString` still reports each one's kind: `[object Array Iterator]`,
      `[object Map Iterator]`, `[object String Iterator]`, and so on.
- [x] `length`, numeric indexing, index assignment, spread, and `for...of`.
- [x] `Array.prototype.toSpliced`.
- [x] Canonical array/string index parsing: keys such as `"01"` are ordinary properties rather than aliases of index
      `1`.
- [x] `Array.prototype.sort` preserves trailing holes, while `toSorted` densifies holes into `undefined` elements,
      like JavaScript.
- [x] Assigning `length` to truncate or extend an array; invalid lengths throw `RangeError`.
- [x] Non-index own properties on arrays (`arr.foo = 1`, `arr.constructor = null`). They are excluded from the JSON
      form, like `JSON.stringify`.
- [x] Numeric arguments coerce as in JS (ToIntegerOrInfinity): `indexOf(x, "1")`, `slice("1", "3")`, `at(null)`,
      `flat(1.9)`, `with(1.5, v)`, `Math.max("3", "2")`, `parseInt("11", "2")`, `(1.5).toFixed("2")`,
      `String.fromCharCode("65")`, and the Uint8Array equivalents. `join(sep)` and `JSON.parse(text)` apply ToString
      (`join(null)` is `"1null2"`, `JSON.parse(123)` is `123`). `Array.from({ length: "2" })` applies ToLength; a
      promise source still throws with an `await` hint rather than JS's silent `[]`. `join`, `Math.*`, `parseInt`,
      and the String and Number methods consult a program object's own `valueOf`/`toString`; the array methods do not
      yet (see ToPrimitive above).

## Strings

- [x] Case/normalization: `toLowerCase`, `toUpperCase`, `normalize`, and the `toLocaleLowerCase`/`toLocaleUpperCase`
      aliases, which ignore their locale argument and apply the default Unicode casing.
- [x] Trimming: `trim`, `trimStart`, and `trimEnd`, plus the Annex B `trimLeft` and `trimRight` aliases.
- [x] Searching/tests: `includes`, `startsWith`, `endsWith`, `indexOf`, `lastIndexOf`, and `search`.
- [x] Slicing/access: `slice`, `substring`, Annex B `substr`, `at`, `charAt`, `charCodeAt`, and `codePointAt`.
- [x] Construction/transformation: `split`, `concat`, `repeat`, `padStart`, `padEnd`, `replace`, and `replaceAll`.
- [x] Regular-expression integration: `match`, `matchAll` (an iterator over matches collected up front), `replace`, `replaceAll`, `split`, and `search`.
- [x] `localeCompare`, with its locales and collator options (`numeric`, `sensitivity`, `caseFirst`,
      `ignorePunctuation`, and the rest) passed to the host collator; there is still no global `Intl`.
- [x] `isWellFormed` and `toWellFormed`.
- [x] `toString`, `length`, numeric indexing, spread, `for...of`, and `[Symbol.iterator]` by Unicode code point.
- [x] Static `String.fromCharCode` and `String.fromCodePoint`.
- [x] Native argument coercion for supported String methods; for example, `includes(1)` and `slice("1")` coerce like
      native JS, `split(undefined)` returns the whole string, and `includes`/`startsWith`/`endsWith` reject regular
      expressions with a native-style `TypeError`. Data objects convert through their own `toString`/`valueOf` (see
      ToPrimitive above). Opaque runtime references still reject as data errors, and `repeat` still requires a finite
      non-negative count.
- [x] Native no-argument parity for `match()`, `matchAll()`, and `search()`; all behave as an empty pattern.
- [x] `String.raw`, on a template object or any `{ raw }` object, including a string `raw`; raw strings and substitutions coerce through their own
      `toString`.
- [x] `match`, `matchAll`, `search`, and `split` read any non-RegExp argument as a pattern string, as `new RegExp(arg)`
      would: `"a1b".match(1)` matches `/1/`, `search(null)` looks for `"null"`, `undefined` is the empty pattern, and
      an object supplies its own `toString`.

## Numbers and Math

- [x] Coercion functions: `Number`, `parseInt`, and `parseFloat`.
- [x] Number predicates/parsers: `Number.isInteger`, `Number.isFinite`, `Number.isNaN`, `Number.isSafeInteger`,
      `Number.parseInt`, and `Number.parseFloat`.
- [x] Number formatting: `toFixed`, `toPrecision`, `toExponential`, `toString`, `valueOf`, and `toLocaleString`, which
      formats through the host's `Intl.NumberFormat`, honoring the locale and options (`style`, `currency`,
      `maximumFractionDigits`, ...); without a locale it formats as `en-US` (`"1,234.5"`), Bun's default.
- [x] `Number.prototype.toString` truncates a fractional radix before validating the 2–36 range; invalid radixes
      throw a catchable `RangeError`.
- [x] Number constants: `MAX_SAFE_INTEGER`, `MIN_SAFE_INTEGER`, `MAX_VALUE`, `MIN_VALUE`, `EPSILON`, `NaN`,
      `POSITIVE_INFINITY`, and `NEGATIVE_INFINITY`.
- [x] Math constants: `PI`, `E`, `LN2`, `LN10`, `LOG2E`, `LOG10E`, `SQRT2`, and `SQRT1_2`.
- [x] Math methods: `random`, `max`, `min`, `abs`, `acos`, `acosh`, `asin`, `asinh`, `atan`, `atan2`, `atanh`,
      `floor`, `ceil`, `round`, `trunc`, `sign`, `sqrt`, `cbrt`, `pow`, `hypot`, `cos`, `cosh`, `sin`, `sinh`,
      `tan`, `tanh`, `log`, `log2`, `log10`, `log1p`, `exp`, `expm1`, `f16round`, `fround`, `clz32`, and `imul`.
- [x] Native zero-argument behavior for `Number()` and `String()`: they produce `0` and `""`, while
      `Number(undefined)` stays `NaN` and `String(undefined)` stays `"undefined"`.
- [x] `++` and `--` use psychoscript numeric coercion (numeric strings increment, plain data objects become `NaN`, Dates
      use their epoch time) and reject opaque runtime references as data errors.
- [x] Unknown static members on global namespaces and on `Number`/`String`/the coercion functions read as `undefined`
      for feature detection. Calling any undefined value reports a native-style `TypeError` naming the callee, for
      example `Math.sum is not a function.` or `JSON.rawJSON is not a function.` Unknown `Promise` statics keep
      their descriptive error.
- [x] `Math.sumPrecise` over finite collections and custom synchronous iterators/generators, rejecting non-number
      elements without coercion.
- [x] Global coercing `isFinite` and `isNaN`; opaque runtime references reject as data errors, like `Number(...)`.

## BigInt

- [x] BigInt arithmetic (`+`, `-`, `*`, `/`, `%`, `**`), bitwise operators and shifts, unary `-` and `~`, `++`/`--`
      and compound assignment, with JS's errors: mixing a BigInt and a number is a `TypeError`, as are `+n`, `>>>`,
      and passing a BigInt where a number is needed (`Math.abs(1n)`); dividing by `0n` or a negative exponent is a
      `RangeError`. Comparisons and `==` work across BigInts, numbers and strings, and Maps and Sets key BigInts by
      value.
- [x] `BigInt(value)` from integers, booleans, and decimal, hex, octal and binary strings; `BigInt.asIntN`,
      `BigInt.asUintN`, and `toString(radix)`, `toLocaleString` (locale and options as for numbers) and `valueOf` on
      the prototype. `new BigInt()` is a `TypeError`.
- [x] A BigInt lies in [-2^N, 2^N) for N = 2^20 − 64 (about 315,000 decimal digits), so no single operator runs for
      long and every value fits the 2^20 bits Firefox and Safari allow; a larger result is a `RangeError` (`Maximum
      BigInt size exceeded`), also where Firefox or Safari refuse it first, and `**` and `<<` refuse before computing
      it. A larger BigInt literal fails to parse with that `RangeError`, as in engines.
- [x] `JSON.stringify` throws a `TypeError` on a BigInt unless the program defines `BigInt.prototype.toJSON`. A BigInt
      in a result fails the same way at the boundary unless `toJSON` is defined, which applies there too; one in a
      host call's arguments always fails, `toJSON` or not;
      `console.log` shows `1n`; snapshots keep BigInts.
- [ ] Boxed BigInts (`Object(1n)`) and `BigInt64Array`/`BigUint64Array`.

## JSON and console

- [x] `JSON.parse` and `JSON.stringify` for supported data objects.
- [x] Numeric/string indentation for `JSON.stringify`.
- [x] `JSON.parse` reviver callbacks, including postorder traversal, deletion through `undefined`, and root replacement.
      Revivers receive `(key, value)` with the holder as `this`.
- [x] `JSON.stringify` function and array replacers. Function replacers receive `(key, value)` in preorder, including
      the root, with the holder as `this`. Array replacers preserve requested property order, deduplicate names, coerce
      number primitives, and ignore non-string/non-number entries. Primitive wrapper entries remain unsupported.
- [x] Captured `console.log`, `console.info`, `console.debug`, `console.warn`, and `console.error`. An Error prints as
      `Error.prototype.toString` would show it (`Error: boom`), wherever it appears in the logged value.
- [x] Captured `console.dir` and `console.table`. A function or Promise prints as `console.log` shows it, in a table
      cell too; nested `undefined` prints as `undefined`.
- [x] Captured `console.assert`, `count`, `countReset`, `group`, `groupCollapsed`, `groupEnd`, `trace`, `time`,
      `timeLog`, and `timeEnd`, worded as in Node. A group indents later lines by two spaces; `assert` and `trace` log
      at the error level, and `trace` prints no stack. `time` reads the wall clock, so a saved run's timer counts the
      time it spent saved. Counters, groups and timers are kept in snapshots.

## Date

- [x] `Date.now`, `Date.parse`, and `Date.UTC`.
- [x] `new Date()` from the current time, epoch milliseconds, a date string, another Date, or local components.
- [x] `Date()` without `new` returns the current time as a string, like JS, but in deterministic ISO format
      rather than the host's locale/timezone string.
- [x] `getTime`, `valueOf`, `toISOString`, `toJSON`, and deterministic ISO `toString`.
- [x] Local getters: `getFullYear`, `getMonth`, `getDate`, `getDay`, `getHours`, `getMinutes`, `getSeconds`, and
      `getMilliseconds`.
- [x] UTC getters: `getUTCFullYear`, `getUTCMonth`, `getUTCDate`, `getUTCDay`, `getUTCHours`, `getUTCMinutes`,
      `getUTCSeconds`, and `getUTCMilliseconds`.
- [x] `getTimezoneOffset`, arithmetic, relational comparison, and `instanceof Date`.
- [x] Date values serialize to ISO strings; invalid dates serialize to `null`.
- [x] Local and UTC Date setters, including native argument coercion, mutation, rollover, invalid-Date recovery, and
      `TimeClip` behavior. On an invalid Date every setter but `setTime` and `set(UTC)FullYear` answers `NaN` without
      writing, so a time set inside an argument's `valueOf` survives.
- [x] `Date.prototype.toUTCString` and its `toGMTString` alias.
- [x] `toDateString` and `toTimeString` in the host's local timezone.
- [x] `toLocaleString`, `toLocaleDateString`, and `toLocaleTimeString` format through the host's
      `Intl.DateTimeFormat`, honoring the locale and options (`timeZone`, `dateStyle`, `weekday`, `hour12`, ...). Without
      a locale they format as `en-US`, Bun's default; without a `timeZone`, in the host's local timezone, like `getHours`
      and `toDateString`.
- [x] Native one-argument Date coercion for supported values, including booleans, null, arrays, and plain objects.
- [x] Date setters, construction, and `Date.UTC` coerce object arguments through their own `valueOf`/`toString` in
      argument order and surface their throws; only the first seven components are converted.
- [x] Native Date loose-equality and default primitive-coercion semantics, using psychoscript's deterministic ISO string
      representation for the string primitive.
- [x] Native `RangeError` branding for invalid `toISOString()` calls.

## Regular expressions

- [x] Literal and `RegExp(pattern, flags)` construction, with or without `new`. `RegExp(re)` without `new` or flags
      returns `re` itself when its `constructor` is `RegExp`.
- [x] `test`, `exec`, and `toString`.
- [x] Readable `source`, `flags`, `lastIndex`, `hasIndices`, `global`, `ignoreCase`, `multiline`, `sticky`, `unicode`,
      `unicodeSets`, and `dotAll`.
- [x] Captures, named groups, match `.index` and `.input`, and stateful global matching. Match results always have
      `groups` (undefined without named groups); group objects have a null prototype.
- [x] Integration with supported String methods, including function replacers.
- [x] Writable `lastIndex`, shared by `exec`, `test`, and the String methods. It is a prototype accessor that stores
      a number, so `re.lastIndex = "12"` reads back `12`, `delete` is a no-op, and `hasOwnProperty("lastIndex")` is
      `false`.
- [x] Match `indices` metadata for the `d` flag, including named groups on `exec`, `match`, and `matchAll` results.
- [x] `RegExp.escape`.

## Iterator

- [x] `Iterator.prototype.map`, `filter`, `take`, `drop`, and `flatMap` on any iterator or generator: lazy, one source
      step per result, closing the source when a callback throws, on early `return()`, or when `for...of` or
      destructuring finishes with it early. Once done or closed a helper stays done, and a callback that re-enters its
      own helper is a `TypeError`. `take`/`drop` coerce their count and reject `NaN` or negative counts with a
      `RangeError`; `flatMap` callbacks must return an iterable or iterator, not a string.
- [x] `Iterator.prototype.reduce`, `toArray`, `forEach`, `some`, `every`, and `find`, closing the source on early exit.
- [x] `Iterator.from(value)` returns iterators and generators as they are, and wraps strings, iterables, and objects
      with a `next` method. `Iterator` itself is abstract: calling or constructing it is a `TypeError`.
- [x] Helpers and `Iterator.from` wrappers have `return()`; collection iterators (`array.values()`) do not, as in JS,
      so an early exit from them leaves them where they were.
- [ ] `Iterator.concat`, `Iterator.zip`, and `Iterator.zipKeyed` (stage 3 proposals).

## Map and Set

- [x] Static `Map.groupBy` over finite collections and custom synchronous iterators/generators, preserving key identity.
- [x] `new Map()` from synchronous iterables of entries.
- [x] Map `get`, `set`, `has`, `delete`, `clear`, `size`, `forEach`, `getOrInsert`, and `getOrInsertComputed`.
      `forEach` is live: entries deleted during the walk are skipped and entries added are visited, as in JS.
- [x] `new Set()` from synchronous iterables.
- [x] Set `add`, `has`, `delete`, `clear`, `size`, and `forEach`.
- [x] Live `keys`, `values`, `entries`, and `[Symbol.iterator]` iterators for Map and Set; a Set-like operand's `keys()`
      may return any iterator or an array. `Set.prototype.keys` is the same function as `values`.
- [x] Spread, `for...of`, `Array.from`, and `Object.fromEntries` integration.
- [x] Map and Set values serialize to `{}` at host/JSON boundaries.
- [x] Set composition and relation methods: `union`, `intersection`, `difference`, `symmetricDifference`, `isSubsetOf`,
      `isSupersetOf`, and `isDisjointFrom`, including supported Set-like operands.
- [x] `WeakMap` (`get`, `set`, `has`, `delete`, `getOrInsert`, `getOrInsertComputed`) and `WeakSet` (`add`, `has`,
      `delete`), constructed from iterables. Keys must be program objects: a primitive or host reference throws
      `Invalid value used as weak map key`, while `has`/`delete`/`get` with one answer `false`/`undefined`. Entries are
      held by a host weak collection, so nothing is retained past the key's own lifetime. As in JS they have no `size`,
      iteration, or `clear`, `structuredClone` rejects them, and they serialize to `{}` at host boundaries.

## URL and URI helpers

- [x] `encodeURI`, `encodeURIComponent`, `decodeURI`, and `decodeURIComponent`.
- [x] `new URL(input, base)`, `URL.canParse`, and `URL.parse`.
- [x] URL `toString`, `toJSON`, and linked `searchParams`.
- [x] Readable URL fields: `href`, `origin`, `protocol`, `username`, `password`, `host`, `hostname`, `port`,
      `pathname`, `search`, and `hash`.
- [x] Writable URL fields except `origin`.
- [x] `new URLSearchParams()` from query strings, data objects, synchronous iterables of pairs, and URLSearchParams.
- [x] URLSearchParams `append`, `delete`, `get`, `getAll`, `has`, `set`, `sort`, `forEach`, `keys`, `values`,
      `entries`, `[Symbol.iterator]`, `toString`, and `size`.
- [x] URL values are their href in `JSON.stringify` and at the host boundary. URLSearchParams are `{}` in
      `JSON.stringify` and their query string at the host boundary.

## ArrayBuffer, DataView and typed arrays

The binary types. Bytes stay inside the program or cross to host functions as copies; the result boundary rejects them
with a hint to encode as text first (`TextDecoder`, `toBase64`, `toHex`).

- [x] `ArrayBuffer`: `new ArrayBuffer(length)`, `byteLength`, `slice` (a copy), `ArrayBuffer.isView`, and the
      `resizable` (always `false`), `maxByteLength` (the length) and `detached` (always `false`) accessors. One buffer
      holds at most 10,000,000 bytes, the cap on what one built-in may allocate (as for array lengths). So does a
      `Buffer`: `Buffer.alloc`, `allocUnsafe` and `allocUnsafeSlow` past it throw Node's `ERR_OUT_OF_RANGE`
      `RangeError` for an invalid size, and `Buffer.concat` or `Buffer.from` past it a `RangeError`.
- [ ] Resizable buffers (`maxByteLength` in the options is a `TypeError`), `resize`, `transfer` and
      `transferToFixedLength` (no buffer is ever detached), `SharedArrayBuffer`, and `Atomics`.
- [x] `Int8Array`, `Uint8Array`, `Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`,
      `Float16Array`, `Float32Array`, `Float64Array`, `BigInt64Array` and `BigUint64Array`, each with its own
      constructor and prototype holding the same methods; `BYTES_PER_ELEMENT` is on each constructor and prototype.
- [x] `new Int16Array(length | array | iterable | array-like | typed array | ArrayBuffer)`, `from` and `of`, and
      Uint8Array's own `fromBase64` (with the `alphabet` and `lastChunkHandling` options) and `fromHex`. A buffer's
      offset and length must line up with the element size. Mixing BigInt and number typed arrays is a `TypeError`.
      A typed array holds at most 10,000,000 bytes, like a buffer. The `from` mapper and `thisArg` see the original
      values, so `Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))` decodes base64. A fractional length truncates
      and `NaN` is 0, as `ToIndex` gives.
- [x] Index reads and writes with JS semantics for the kind (an Int8Array wraps, a Uint8ClampedArray clamps and
      rounds, a Float32Array rounds, a BigInt64Array takes BigInts): out-of-range writes are ignored, indexes cannot
      be deleted. `buffer`, `length`, `byteLength` and `byteOffset` are prototype accessors, so `Object.keys` lists
      only indexes.
- [x] Every typed array sits on an `ArrayBuffer`, its `buffer` (always the same one). `new Int32Array(buffer, offset,
      length)` and `subarray` make views on its memory: views over one buffer see each other's writes, share its
      identity (`a.buffer === b.buffer`), and keep both across a suspend and resume.
- [x] `at`, `slice`, `subarray` (a view on the same bytes), `set`, `fill`, `reverse`, `copyWithin`, `toReversed`,
      `toSorted`, `with`, `indexOf`, `lastIndexOf`, `includes`, `join`, `toString`, and live `keys`, `values`,
      `entries`, and `[Symbol.iterator]` iterators, and Uint8Array's own `toBase64` (with `alphabet` and
      `omitPadding`), `toHex`, `setFromBase64` and `setFromHex`. The index arguments of `with` and `copyWithin` on the
      kinds other than Uint8Array convert through a program `valueOf`, in order, as in JS; search values do not
      (`bytes.includes("1")` is `false`), and `lastIndexOf(x, undefined)` searches from index 0 while `lastIndexOf(x)` searches from the end, as in JS.
- [x] Spread, destructuring, `for...of`, `yield*`, `Array.from`, and `new Set(bytes)`. `Array.isArray` is false.
- [x] String coercion joins with commas; `JSON.stringify` gives `{"0":1,...}`; `console.log` prints
      `Int16Array(n) [...]`.
- [x] Callback methods `forEach`, `map`, `filter`, `find`, `findIndex`, `findLast`, `findLastIndex`, `some`, `every`,
      `reduce`, and `reduceRight`, sharing the Array implementations; the callback receives `(value, index, array)`.
      `map` and `filter` return typed arrays of the receiver's kind, converted like index writes (`map((b) => b * 100)` on
      `[1, 2, 3]` is `[100, 200, 44]`); `reduce` on an empty typed array without an initial value is a `TypeError`.
- [x] `sort` in place, numeric ascending by default (`[10, 9, 1]` sorts to `[1, 9, 10]`) or by comparator.
- [x] `DataView`: `new DataView(buffer, offset, length)`, the `buffer`, `byteLength` and `byteOffset` accessors, and
      `get`/`set` for Int8, Uint8, Int16, Uint16, Int32, Uint32, Float16, Float32, Float64, BigInt64 and BigUint64
      in either byte order. The index and value convert before the bounds are checked, and reading or writing past the
      end is a `RangeError`. It shares memory with the buffer's other views.
- [ ] A shared `%TypedArray%`: each kind's prototype inherits `Object.prototype` and has the methods itself, so
      `Object.getPrototypeOf(Int8Array)` is `Function.prototype`. The Rust implementation is the same; the two would
      change together.
- [ ] Subclassing a typed array or `DataView`, and `Symbol.species`: `map`, `filter`, `slice` and `subarray` make the
      receiver's own kind (a Buffer makes a Buffer), and `from` and `of` take only the built-in constructors.
- [ ] A typed array converts an element without calling the object's own `valueOf` when it is written by index,
      `defineProperty` or `fill`, or read from an array, iterable or array-like by the constructor, `from` or `set`. The
      callback methods read `length` through the property, `join` converts an object separator without its own
      `toString`, there is no `toLocaleString`, and numeric keys that are not indexes (`"-0"`, `"1.5"`) are ordinary
      properties.

## Buffer

Node's `Buffer`, where the host has one (Node and Bun; not browsers). It is a `Uint8Array`, so every `Uint8Array`
method works on it, and its text conversions default to UTF-8.

- [x] `Buffer.from(string, encoding)`, `Buffer.from(bytes | array | array-like | { type: "Buffer", data })`,
      `alloc`, `allocUnsafe`, `concat`, `byteLength`, `compare`, `isBuffer`, `isEncoding`, `of`, and `copyBytesFrom`, with the encodings
      utf8, hex, base64, base64url, latin1/binary, ascii, and utf16le/ucs2. An unknown encoding is a `TypeError` with
      code `ERR_UNKNOWN_ENCODING`, except in `byteLength`, which counts it as UTF-8 like Node. `Buffer.from(bytes, offset,
      length)` copies all the bytes, as Node ignores the offset and length for anything but an `ArrayBuffer`;
      `Buffer.from(arrayBuffer, offset, length)` is a view on its memory. The
      constructor inherits `Uint8Array`'s statics, so `Buffer.fromHex` and `Buffer.fromBase64` make Uint8Arrays.
- [x] `toString(encoding, start, end)` (so string coercion and templates give UTF-8 text), `toJSON` as
      `{ type: "Buffer", data }`, `slice` and `subarray` as Buffer views on the same bytes, `equals`, `compare`,
      `indexOf`, `lastIndexOf`, `includes`, `write`, `fill`, `copy`, and the `read`/`write` integer and float methods
      (with the lowercase `readUint*`/`writeUint*` aliases).
      `console.log` prints `<Buffer ..>`.
- [x] The inherited `Uint8Array` methods that make new bytes (`map`, `filter`, `slice`, `subarray`, also called
      through `Uint8Array.prototype`) make a Buffer from a Buffer, as JS's species does.
- [x] A host Buffer crosses into the program as a Buffer, and a program Buffer crosses out as one; snapshots keep it.
- [x] The 64-bit `readBigInt64*`/`readBigUInt64*` and `writeBigInt64*`/`writeBigUInt64*` methods, which take and return
      BigInts.

## Web platform helpers

- [x] `atob` and `btoa` with forgiving-base64 decoding and WebIDL string conversion; invalid input throws a
      `TypeError`, since there is no `DOMException`.
- [x] `crypto.randomUUID()` and `crypto.getRandomValues(typedArray)` for the integer kinds.
- [x] `structuredClone(value)` deep-copies primitives, plain objects (own enumerable string keys onto a plain object;
      the prototype is not kept), arrays (holes and extra keys kept), Map, Set, Date, RegExp (`lastIndex` reset to 0),
      ArrayBuffer, typed arrays, DataView (each buffer copied once, so views keep sharing it), and errors (standard `name`, `message`, `cause`, and `stack`; other names become `Error`, extra
      fields drop). Shared references stay shared in the copy, and the copy is extensible even when the source was
      frozen. Functions, symbols, promises, iterators, URL, Headers, and host references cannot be cloned; without a
      `DOMException`, the failure is a `TypeError` whose message starts with `DataCloneError:`.
- [x] `TextEncoder` and `TextDecoder` for UTF-8, UTF-16LE and UTF-16BE, including their WHATWG aliases;
      unsupported labels are a `RangeError`. `TextDecoder` accepts the
      `fatal` and `ignoreBOM` options. `decode` takes an ArrayBuffer, a typed array or a DataView; `decode(chunk, { stream: true })` accepts incremental input;
      `decode()` flushes the stream. `encodeInto(text, bytes)` returns `{ read, written }`.
- [x] `new Headers()` from records, synchronous iterables of pairs, and Headers, wrapping the host's `Headers`: names
      fold to lowercase, values are normalized and combined, and invalid names or values throw a `TypeError`.
- [x] Headers `append`, `delete`, `get`, `getSetCookie`, `has`, `set`, `forEach`, `keys`, `values`, `entries`, and
      `[Symbol.iterator]`; iteration is live and sorted by name, with `set-cookie` values kept apart.
- [x] Headers serialize to a `{ name: value }` object in JSON, in results, and in host function arguments.
- [x] `DOMException(message, name)` (TypeScript engine; inherits from `Error`, with legacy `code` getter and
      constants; crosses the host boundary in both directions and survives `structuredClone`). `atob`/`btoa` and
      `structuredClone` continue throwing `TypeError` for parity with existing behavior.
- [x] `AbortController` and `AbortSignal` (TypeScript engine): `controller.signal`, `controller.abort(reason)`,
      `signal.aborted`, `signal.reason`, `signal.onabort`, `signal.throwIfAborted()`, `addEventListener` (with
      `once`, `capture`, `signal`, deduplication, and `{ handleEvent }`), `removeEventListener`,
      `AbortSignal.abort(reason)`, `AbortSignal.timeout(ms)`, and `AbortSignal.any(signals)`. Program
      `AbortSignal`s cross to host functions as linked host `AbortSignal`s (including across suspend/resume for
      queued/idempotent/durable calls); host-owned `AbortSignal` and `AbortController` objects are not exposed into
      the program.
- [ ] `Request`, `Response`, and `Blob`.
- [x] A host-provided streaming fetch response exposes `type`, `bodyUsed`, `clone()`, whole-body readers, a default stream reader (with `closed`) and `for await` iteration. `arrayBuffer()` crosses as a `Uint8Array`. `blob()`, `formData()` and the body's `tee`, `pipeTo` and `pipeThrough` throw a TypeError.
- [ ] `crypto.subtle` and `TextDecoder` encodings other than UTF-8, UTF-16LE and UTF-16BE.

## Host functions

Host functions a host opts in through `Host.fn`, `Host.getter`, `Host.durableFn`, and `Host.namespace`, given to
`Runtime.make` as `globals` (plain objects of them nest). Nothing is exposed unless a host provides it.

- [x] Each host function is callable, run with `this` undefined, and constructible only when marked `constructible`.
      Host functions may carry own properties (`properties` on `Host.fn` and `Host.durableFn`, or own enumerable
      properties on plain host functions) so one global or returned handle can be both callable and expose members.
      The program sees the function's own `name` and `length`, or those of `source` when given.
- [x] `Host.getter(f, options)` attaches a lazy, getter-only property on a host object or `properties` record; `f(call)`
      runs only when read and may return a plain value, a Promise, or an Effect (blocking the property read until it
      settles). Results cross through the normal host boundary, and getters on host globals survive suspend/resume.
- [x] `Host.namespace` is a lazy tree: `keys(path, runId)` answers `Object.keys`, `Object.getOwnPropertyNames`, and
      `for...in`, and `resolve(path, runId)` gives the function a call reaches or a failure the call throws.
- [x] A call's `type`: `sync` blocks the program until the function (or the Promise it returns) completes; `async`
      hands the program a promise at once and starts the work eagerly; `sync-thenable` blocks, and an object result
      can also be awaited or chained. An `idempotent` async call is interrupted by a suspend and called again, with
      the same key, on resume; `idempotent` is `true` or a predicate on the arguments, decided once when the call
      is queued and kept in the saved call; otherwise a suspend fails while a call is running. `Host.durableFn` keeps
      its work running across a suspend through `start`, `wait`, and `cancel`.
- [x] `Host.observe(value, { before, after })` (Promise and Effect APIs) hooks a `Host.Fn`, `Host.DurableFn`,
      `Host.Getter`, `Host.Namespace` or plain JS function: `before` runs before each attempt and its failure stops the call, and
      `after` runs once when the value, Promise, Effect or `HostWork` the function gave has ended (`success`,
      `failure`, `interrupted`), but not while a suspend detaches the call. A durable function's `before` runs once,
      before `start`, and never on a resume; `after` runs when `wait` ends, or when `cancel` ends a real abort that
      `wait` did not report, and a `start` stopped by a suspend reports nothing; a phase stopped before its `before`
      finished reports nothing either. Within a run, a durable call's
      `before` and `after` get the same call object; a run resumed in a fresh runtime has no `start`, so its
      `after` gets a new object with the same `key` and `args`. A namespace observes what `resolve(path)` gives (a
      `HostFailure` passes through), and function members of properties are observed with their key appended to
      `path`; the hook's call also has the
      arguments and the call's `key`. A plain JS function is lowered as a plain host global (sync, taking functions,
      its own name and length) before it is observed. Observing keeps the kind and options; a sync function with sync
      hooks stays synchronous in the Promise API. The Promise API's observed call has no `context`; the Effect API's
      has the run's context.
- [x] Every value crossing in either direction is converted, never shared: plain objects and arrays are copied,
      `Date`, `RegExp`, `URL`, `URLSearchParams`, `Headers`, `Map`, `Set`, and `Uint8Array` become fresh copies with
      their contents converted. Typed arrays keep their kind, including `Buffer`. An `ArrayBuffer` crosses in either
      direction as a `Uint8Array` by default or as an `ArrayBuffer` with `translate: { arrayBuffers: "preserve" }`.
      A program `DataView` reaches a host function as a `Uint8Array` copy of exactly the bytes it views.
      Errors cross as errors with their name, message, `cause`, and own enumerable data, and a `__proto__` key is
      dropped. Functions, generators,
      un-awaited promises, and symbols cannot be passed in; a class instance, a symbol, or a BigInt cannot come out.
- [x] A host function inside a result becomes a program function whose calls cross the same way, so a result can
      carry methods (`res.json()`) whose host closures keep the host state. Diagnostics name it by its path
      (`fetch.json`). Like any program function it vanishes at the data boundary.
- [x] A host `Promise` becomes a program promise. Whatever host code returns, resolves, throws, or rejects with
      crosses the same way, so `catch (e)` receives a copy of the thrown value (an `Error` of the matching type, or
      plain data).
- [x] An Error crosses, in either direction, as its name, message, `cause`, and own enumerable data, so Node's
      `code`, `errno`, `syscall`, and `path` reach the program and `err.code === "ENOENT"` works. `stack` stays on its
      own side, no field may shadow an Error method, and a field that cannot cross (a class instance, a function) is
      left behind rather than replacing the error.
- [ ] Program functions as arguments to host code (callbacks such as `forEach`).
- [ ] Host classes. Stateful host objects are expressed as closures; a declared method table would be the next
      step if `new X()` in a program is ever needed.

## Errors and diagnostics

- [x] `Error`, `TypeError`, `RangeError`, `SyntaxError`, `ReferenceError`, `EvalError`, and `URIError`, callable with
      or without `new`.
- [x] `AggregateError` with the `(errors, message?)` signature and an own `errors` array, constructed directly or by
      an all-rejected `Promise.any`; direct construction accepts custom synchronous iterators and generators. Without
      a message it has no own `message`, as in JS, and inherits `""`.
- [x] Error `name`/`message`, error inheritance through `instanceof`, and plain-data serialization. `message` is an own
      non-enumerable property and `name` is inherited, as in JS, so `Object.keys(err)` is `[]` for a plain error. The
      result boundary still emits `{ name, message, ...own enumerable }`, so a field such as `code` crosses. `cause` is
      non-enumerable: a host Error carries it, and this JSON form does not. An uncaught error's diagnostic
      carries a 1-based line and column in the submitted source, that of its stack's innermost frame.
- [x] Every Error has an own non-enumerable string `stack` in V8's format: `name: message`, then
      `    at fn (<program>:line:col)` lines. As in V8, the frames are taken when the error is made and the header when
      `stack` is first read, so a subclass constructor that sets `this.name` shows in it; the value is then fixed until
      assigned. The header reads `name` and `message` as data: a program getter there is not run and reads as
      `undefined`, as in Bun (Node runs it). `stack` is a data property, as in Bun (Node's is an accessor).
      `new Error()` lists up to 10 program frames, innermost first (built-in frames are skipped, and top-level code is
      a bare `at <program>:line:col`), then, as V8's async stack traces, an `at async name (<program>:line:col)` line
      for each async function (or the program) awaiting the one it ran in, at its `await`. A built-in's failure has
      the stack of the expression that raised it. A host function's failure has the stack of the call, also when it
      is awaited later; Node gives an error from its own async I/O no program frames at all. A host Error's own
      `stack` never crosses, so no host path appears.
- [ ] `Error.captureStackTrace`, `Error.stackTraceLimit`, and async frames through `then` handlers and combinators
      (V8's `at async Promise.all (index 0)`).
- [x] `instanceof` against any constructor with a `prototype`, including every built-in and `Function`.
- [x] Derived error constructors extend `Error` itself: `Object.getPrototypeOf(TypeError) === Error`, so
      `TypeError.isError` is inherited, and `TypeError.prototype` inherits from `Error.prototype`.
- [x] Catchable user throws, runtime failures raised during interpreted evaluation, and awaited host failures; parse/compile failures, cooperative timeout, and output bounding remain outside program
      `catch`.
- [x] Source locations on unsupported-syntax diagnostics. The diagnostic names the rejected node type and attaches a
      short orientation to the supported subset; this matrix is the full reference.
- [x] Host failure messages and underlying causes reach the diagnostic.
- [x] A tagged template whose tag is a template literal (for example ``` `a ``b`` c` ```) or another tagged template
      whose result is not callable (for example ``` String.raw`a ``b`` c` ```) raises the same catchable `TypeError`
      pointing at the following template's opening backtick, noting that an unescaped backtick closed the template and
      suggesting `` \` `` for a literal backtick. Dead branches and other non-callable tags are unchanged.
- [x] Caught errors do not distinguish user throws, interpreter failures, and host failures; a program sees one
      Error-shaped value in `catch`, rejection handlers, and `Promise.allSettled` reasons. It always has `name` and
      `message`, plus `cause` and own data when the failure carried them. This is deliberate: the program should
      handle a failure the same way regardless of where it originated.
- [x] Failures raised by the interpreter are `TypeError`s unless JavaScript names them otherwise (`RangeError`,
      `ReferenceError`, `SyntaxError`, `URIError`), so `e instanceof TypeError` and `e.constructor === TypeError`
      hold. Unsupported syntax reached at runtime is a `SyntaxError`; awaited host failures stay plain `Error`.
      Host errors escaping a built-in (`(1).toFixed(200)`) become the same-named program error at the call.
      A failure raised inside a promise a built-in created (`Promise.all(1)`, `Promise.race([])`, a resolution cycle)
      is located at the call that created the promise.
- [x] One failure is one error object: every `catch`, rejection handler, and `allSettled` reason for the same
      failure sees the identical value, so `a === b` holds after awaiting the same rejected promise twice.
- [x] Rethrowing an interpreter failure keeps its diagnostic: `catch (e) { throw e }` still reports the original
      kind and source location.
- [x] A failed run's diagnostic message is what Node prints for an uncaught error, without a source excerpt:
      `name: message` and the stack, whoever raised it, as `err.stack` gives it (`Error: x`, then
      `    at f (<program>:3:3)` lines). A program Error reports its `stack`, so a rethrown one names where it was
      made, as in V8; a `stack` the program replaced is reported as it is, with the throw's line added when it names
      no frame. A syntax error has one `at <program>:line:col` line, as in QuickJS, then a blank line and the source
      there, as Babel shows it: the line before and the error's line, numbered, and a `^` under the column (a line
      longer than 120 UTF-16 units shows the 120 around the column, with `…` where it is cut, and no line before).
      Where acorn only says `Unexpected token`, the message names it as V8 does: `Unexpected token '}'`,
      `Unexpected identifier 'name'`, `Unexpected string`, `Unexpected template string`, `Unexpected number` or
      `Unexpected end of input`. Another thrown value reports as
      `Uncaught <value>` and the stack of the `throw`, as a browser console does; Node prints only the value, with no
      location. A host function's failure, `Host.fail` included, reports as an `Error` with the stack of the call and
      keeps its `kind`; where Node would show no program frame or the host's own, the call says where the program
      failed. Unhandled rejection warnings read the same after their `Unhandled rejection from an un-awaited
      promise: ` prefix. `location` is the stack's innermost frame.
