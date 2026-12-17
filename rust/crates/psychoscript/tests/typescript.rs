//! Erasable TypeScript across the Rust API: parity with the reference recording embedded below
//! (`PARITY_JSON`, taken from `conformance/typescript.json` at `cd6efb0`), the compiler's edge cases,
//! `compile_module_with`, sessions, live sessions, boot images, compiled-module durability, and snapshot
//! backwards compatibility. Everything here is deterministic and runs under the GC-stress and round-trip modes.

#![cfg(feature = "compiler")]

use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use psychoscript::{
    CompileOptions, CompiledModule, Data, Diagnostic, DiagnosticKind, Extension, HostFunction,
    HostValue, ProgramOptions, RunOutcome, Runtime, Snapshot, Val, from_bytes, to_bytes,
};
use serde_json::json;

#[path = "../../../conformance/reference.rs"]
mod reference;

use reference::same;

/// Every case of the reference's `conformance/typescript.json`, embedded because `conformance/` carries no Rust
/// TypeScript recording.
const PARITY_JSON: &str = r#"{
  "cases": [
    {"name":"var annotations and definite assignment","code":"const x: number = 1\nlet y: string = \"hi\"\nlet z!: boolean\nz = true\nvar w: number | null = null\nconst { a, b = 2 }: { a: number; b?: number } = { a: 5 }\nconst [first, second]: [string, number] = [\"k\", 9]\nreturn [x, y, z, w, a, b, first, second]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[1,"hi",true,null,5,2,"k",9],"logs":[]}},
    {"name":"interface, type aliases, and type/value name merging","code":"interface Base { id: number }\ninterface User<T> extends Base {\n  readonly name: string\n  meta?: T\n  (x: number): string\n  new (x: number): object\n  [key: string]: unknown\n}\ntype ID = string | number\ntype Mapped<T> = { -readonly [K in keyof T as `get_${string & K}`]-?: T[K] extends number ? string : boolean }\ntype Tuple = [first: number, second?: string, ...rest: boolean[]]\nconst obj = { a: 1, b: \"x\" }\ntype Key = keyof typeof obj\nconst k: Key = \"a\"\nconst u: Pick<User<ID>, \"id\" | \"name\"> = { id: 1, name: \"ada\" }\ntype Inferred<T> = T extends infer Q extends string ? Q : never\ntype Merged = { a: number }\nconst Merged = 42\ninterface Bar { x: number }\nclass Bar { x = 7 }\nreturn [k, u, Merged, new Bar().x]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":["a",{"id":1,"name":"ada"},42,7],"logs":[]}},
    {"name":"as and satisfies expressions and precedence","code":"const o = { a: 1 as number, b: \"x\" } satisfies Record<string, unknown>\nconst sum = (o.a as number) + 1\nconst sum2 = 1 + 2 as number\nconst eq = o.a as number === 1\nconst cmp1 = o.a as number < 2\nconst cmp2 = 0 < o.a as number\nconst chained = o.a as unknown as number\nconst lit = { x: 1, y: [2, 3] } as const\nlet target: unknown = 0\n;(target as any) = 5\ntarget as any = 7\nreturn [sum, sum2, eq, cmp1, cmp2, chained, lit.x, target]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[2,3,true,true,true,1,1,7],"logs":[]}},
    {"name":"non-null assertions in expressions chains calls and assignments","code":"const o: { f?: (x: number) => number; n?: { v: number }; k?: number } = {\n  v: 100,\n  f(this: { v?: number }, x: number): number { return (this.v ?? 0) + x },\n  n: { v: 5 },\n  k: 1,\n} as any\nconst a = o.f!(3)\nconst b = o.n!.v\nconst c = o?.n!.v\nconst d = o.n!!.v\nlet x: number | null = 1\nx! = 2\nx!++\nconst obj: { a?: number; b?: number } = { a: 10, b: 20 }\nobj.a! += 5\nlet p: number | null = 0\nlet q: number | null = 0\n;[p!, q!] = [7, 8]\n;({ a: p! } = { a: 9 })\ndelete o!.k\nclass Sup { v = 1 }\nclass Sub extends Sup { m() { super.v! = 5; super.v!++; return this.v } }\nreturn [a, b, c, d, x, obj.a, p, q, \"k\" in o, new Sub().m()]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[103,5,5,5,3,15,9,8,false,null],"logs":[]}},
    {"name":"generics functions arrows classes calls new tagged templates and instantiation","code":"function id<T, U extends T = T>(x: T, y?: U): [T, U | undefined] { return [x, y] }\nconst f = <T,>(x: T): T => x\nconst f2 = <const T extends string>(x: T): T => x\nconst af = async <T>(x: T): Promise<T> => x\nconst fnExpr = function<T>(x: T): T { return x }\nconst g = id<number>\nconst opt: { fn?: <T>(x: T) => T } = { fn: id }\nconst map = new Map<string, Array<number>>([[\"a\", [1, 2]]])\nconst nested: Record<string, Map<string, Set<number>>> = {}\ntype Defaulted<T = Array<number>> = T\nconst defVal: Defaulted = [3]\nfunction tag<T>(s: TemplateStringsArray, v: T): [string, T] { return [s[0]!, v] }\nreturn [\n  id<number>(1, 2),\n  f<string>(\"ok\"),\n  f2(\"const\"),\n  await af<number>(4),\n  fnExpr<boolean>(true),\n  g(5),\n  opt.fn?.<number>(6),\n  map.get(\"a\"),\n  Object.keys(nested),\n  defVal,\n  tag<number>`hi ${7 as number}`,\n]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[[1,2],"ok","const",4,true,[5,null],[6,null],[1,2],[],[3],["hi ",7]],"logs":[]}},
    {"name":"generic vs comparison and ternary disambiguation","code":"const a = 1, b = 2, c = 0\nconst cond = true\nconst paren = cond ? (a) : b => b\nconst typed = cond ? (x: number): number => x + 1 : y => y\nconst body = cond ? x => (a) : y => y\nreturn [a < b > c, a < b > -1, cond ? (1) : 2, (false ? 1 : 2), paren, typed(1), body(0)]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[true,true,1,2,1,2,1],"logs":[]}},
    {"name":"top-level await and for await","code":"const seen: number[] = []\nfor await (const n of [1, 2] as number[]) seen.push(n)\nreturn [seen, await Promise.resolve(3 as number)]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[[1,2],3],"logs":[]}},
    {"name":"typed arrow functions and optional and rest params","code":"const f = (a: number, b?: string, c: number = 10, ...rest: boolean[]): [number, string | undefined, number, number] =>\n  [a, b, c, rest.length]\nconst g = async (x: number): Promise<number> => x * 3\nconst h = ({ a }: { a: number }, [b]: [number]): number => a + b\nreturn [f(1, undefined, undefined, true, false), await g(4), h({ a: 2 }, [3])]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[[1,null,10,2],12,5],"logs":[]}},
    {"name":"explicit this parameter and type predicates","code":"function greet(this: { name: string }, prefix: string): string {\n  return prefix + this.name\n}\nfunction isNum(x: unknown): x is number { return typeof x === \"number\" }\nfunction assertStr(x: unknown): asserts x is string {\n  if (typeof x !== \"string\") throw new Error(\"not string\")\n}\nfunction assertOk(x: unknown): asserts x {\n  if (!x) throw new Error(\"falsy\")\n}\nassertStr(\"ok\")\nassertOk(1)\nreturn [greet.length, greet.call({ name: \"world\" }, \"hi \"), isNum(1), isNum(\"a\")]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[1,"hi world",true,false],"logs":[]}},
    {"name":"function and class overloads in strict mode","code":"\"use strict\"\nfunction combine(a: number, b: number): number;\nfunction combine(a: string, b: string): string;\nfunction combine(a: number | string, b: number | string): number | string {\n  return (a as any) + (b as any)\n}\nclass Pair {\n  v: number | string\n  constructor(x: number);\n  constructor(x: string);\n  constructor(x: number | string) { this.v = x }\n  fmt(prefix: string): string;\n  fmt(prefix: number): string;\n  fmt(prefix: string | number): string { return String(prefix) + \":\" + String(this.v) }\n}\nreturn [combine(1, 2), combine(\"a\", \"b\"), new Pair(7).fmt(\"n\")]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[3,"ab","n:7"],"logs":[]}},
    {"name":"class modifiers abstract declare index signatures and field semantics","code":"interface HasTag { readonly tag: string }\nabstract class Base<T> implements HasTag {\n  public readonly tag: string = \"base\"\n  public static count: number = 0\n  private static readonly secret: number = 99\n  declare ghost: number\n  abstract val: T\n  [key: string]: unknown\n  protected constructor(protected_v: T) {\n    Base.count++\n    this._v = protected_v\n  }\n  private _v: T\n  public abstract get(): T\n  protected read(): T { return this._v }\n  public static getSecret(): number { return Base.secret }\n}\nclass Sub extends Base<number> {\n  val: number\n  uninit: number\n  public override get(): number { return this.read() }\n  constructor(n: number) {\n    super(n)\n    this.val = n\n  }\n}\nconst s = new Sub(42)\nclass ModNames {\n  public = 1\n  private() { return 2 }\n  readonly = 3\n  declare = 4\n  override = 5\n  abstract = 6\n  static public = 7\n}\nconst mn = new ModNames()\nreturn [\n  s.tag, s.get(), s.val, \"uninit\" in s, s.uninit === undefined, \"ghost\" in s, Base.count, Base.getSecret(),\n  mn.public, mn.private(), mn.readonly, mn.declare, mn.override, mn.abstract, ModNames.public,\n]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":["base",42,42,true,true,false,1,99,1,2,3,4,5,6,7],"logs":[]}},
    {"name":"object literal typed and generic methods and accessors","code":"const obj = {\n  _v: 1 as number,\n  m<T>(this: { _v: number }, x: T): [number, T] { return [this._v, x] },\n  get v(): number { return this._v },\n  set v(n: number) { this._v = n },\n}\nobj.v = 7\nreturn [obj.m<string>(\"hi\"), obj.v]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[[7,"hi"],7],"logs":[]}},
    {"name":"import type and export type erasure","code":"import type { Foo } from \"missing-a\"\nimport type Def from \"missing-b\"\nimport type * as NS from \"missing-c\"\nimport { type Bar } from \"missing-d\"\nimport Def2, { type Baz, a } from \"mod\"\nexport type { Foo, Def, NS, Bar, Baz }\nexport type * from \"missing-e\"\nexport type * as Re from \"missing-f\"\nexport interface ExportedI { x: number }\nexport type ExportedT = string\nexport declare const exportedDecl: number\nexport function exportedOverload(x: number): number;\nexport namespace ExportedNs { export type Inner = number }\nexport { type ExportedI }\nexport as namespace GlobalLib\nreturn [Def2.b, a]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[20,10],"logs":[]}},
    {"name":"declare ambient does not shadow host globals","code":"declare const double: (n: number) => number\ndeclare let x: string\ndeclare var y: number\ndeclare function noop(): void\ndeclare class Ghost { constructor(a: number) }\ndeclare abstract class AbsGhost {}\ndeclare enum AmbientE { A, B }\ndeclare const enum AmbientCE { C }\ndeclare namespace AmbientNS { const k: number }\ndeclare module \"ambient-mod\" { export const m: number }\ndeclare global { interface Window { custom: number } }\nreturn double(21)","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":42,"logs":[]}},
    {"name":"type-only namespaces erased","code":"namespace Empty {}\nnamespace TypesOnly {\n  export type T = number\n  export interface I { x: T }\n  namespace Inner {\n    type U = string\n  }\n}\nnamespace A.B {\n  export type C = boolean\n}\nconst x: TypesOnly.T = 9\nconst y: A.B.C = true\nreturn [x, y]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[9,true],"logs":[]}},
    {"name":"catch annotation and repl trailing type declarations","code":"let msg: string = \"\"\ntry {\n  throw new Error(\"boom\")\n} catch (e: unknown) {\n  msg = (e as Error).message\n}\nmsg\ntype Trailing = number\ninterface AlsoTrailing {}","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":"boom","logs":[]}},
    {"name":"type-only program returns null","code":"type A = number\ninterface B { x: A }","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":null,"logs":[]}},
    {"name":"contextual keywords as identifiers and newline rules","code":"const type = 1\nconst declare = 2\nconst abstract = 3\nconst namespace = 4\nconst module = 5\nconst as = 6\nconst satisfies = 7\nconst afterBang = 1\n!false\nconst afterAs = 1\nas\nconst afterSat = 1\nsatisfies\nreturn [type, declare, abstract, namespace, module, as, satisfies]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":[1,2,3,4,5,6,7],"logs":[]}},
    {"name":"Function.prototype.toString on TypeScript functions and methods","code":"function f(x: number): number { return x }\nconst id = <T>(x: T): T => x\nabstract class A {\n  public m(x: number): number { return x }\n  public static sm(x: number): number { return x }\n  protected static override async *gen<T>(x: T): AsyncGenerator<T> { yield x }\n}\nreturn [f.toString(), id.toString(), A.toString(), A.prototype.m.toString(), A.sm.toString(), A.gen.toString()]","typescript":true,"compile":{"ok":true},"execute":{"ok":true,"value":["function f(x: number): number { return x }","<T>(x: T): T => x","abstract class A {\n  public m(x: number): number { return x }\n  public static sm(x: number): number { return x }\n  protected static override async *gen<T>(x: T): AsyncGenerator<T> { yield x }\n}","m(x: number): number { return x }","sm(x: number): number { return x }","async *gen<T>(x: T): AsyncGenerator<T> { yield x }"],"logs":[]}},
    {"name":"refuse enum","code":"const a = 1\nenum Color { Red, Green }","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:2:1","location":[2,1]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:2:1","location":[2,1]},"logs":[]}},
    {"name":"refuse const enum in unreached block","code":"if (false) { const enum Dir { Up, Down } }","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:14","location":[1,14]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:14","location":[1,14]},"logs":[]}},
    {"name":"refuse export enum","code":"export enum E { A }","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:8","location":[1,8]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:8","location":[1,8]},"logs":[]}},
    {"name":"refuse namespace with values","code":"const a = 1\nnamespace N { export const x = 1 }","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:2:1","location":[2,1]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:2:1","location":[2,1]},"logs":[]}},
    {"name":"refuse nested namespace with values","code":"namespace Outer {\n  type T = number\n  namespace Inner { export const x = 1 }\n}","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:1:1","location":[1,1]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:1:1","location":[1,1]},"logs":[]}},
    {"name":"refuse constructor param property","code":"class A {\n  constructor(x: number, private readonly y: string = \"a\") {}\n}","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript parameter properties are not supported. Declare and assign the field in the constructor instead.\n    at <program>:2:26","location":[2,26]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript parameter properties are not supported. Declare and assign the field in the constructor instead.\n    at <program>:2:26","location":[2,26]},"logs":[]}},
    {"name":"refuse class decorator","code":"const a = 1\n@dec\nclass A {}","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Decorators are not supported.\n    at <program>:2:1","location":[2,1]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Decorators are not supported.\n    at <program>:2:1","location":[2,1]},"logs":[]}},
    {"name":"refuse member decorator","code":"class A {\n  @dec\n  m() {}\n}","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Decorators are not supported.\n    at <program>:2:3","location":[2,3]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Decorators are not supported.\n    at <program>:2:3","location":[2,3]},"logs":[]}},
    {"name":"refuse param decorator","code":"class A {\n  m(@dec x: number) {}\n}","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Decorators are not supported.\n    at <program>:2:5","location":[2,5]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Decorators are not supported.\n    at <program>:2:5","location":[2,5]},"logs":[]}},
    {"name":"refuse import equals","code":"const a = 1\nimport fs = require(\"fs\")","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:2:1","location":[2,1]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:2:1","location":[2,1]},"logs":[]}},
    {"name":"refuse import type equals","code":"import type fs = require(\"fs\")","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:1:1","location":[1,1]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:1:1","location":[1,1]},"logs":[]}},
    {"name":"refuse export equals","code":"const x = 1\nexport = x","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript 'export =' declarations are not supported.\n    at <program>:2:1","location":[2,1]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: TypeScript 'export =' declarations are not supported.\n    at <program>:2:1","location":[2,1]},"logs":[]}},
    {"name":"refuse angle bracket assertion","code":"const x = 1\nconst y = <number>x","typescript":true,"compile":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Angle-bracket type assertions are not supported. Use 'as' instead.\n    at <program>:2:11","location":[2,11]}},"execute":{"ok":false,"error":{"kind":"UnsupportedSyntax","message":"SyntaxError: Angle-bracket type assertions are not supported. Use 'as' instead.\n    at <program>:2:11","location":[2,11]},"logs":[]}},
    {"name":"js mode refuses type annotation","code":"const x: number = 1","typescript":false,"compile":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Unexpected token ':'. Code must be plain JavaScript written as a program body.\n    at <program>:1:8\n\n> 1 | const x: number = 1\n    |        ^","location":[1,8]}},"execute":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Unexpected token ':'. Code must be plain JavaScript written as a program body.\n    at <program>:1:8\n\n> 1 | const x: number = 1\n    |        ^","location":[1,8]},"logs":[]}},
    {"name":"js mode refuses decorator as ParseError","code":"@dec class A {}","typescript":false,"compile":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Decorators are not supported.\n    at <program>:1:1\n\n> 1 | @dec class A {}\n    | ^","location":[1,1]}},"execute":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Decorators are not supported.\n    at <program>:1:1\n\n> 1 | @dec class A {}\n    | ^","location":[1,1]},"logs":[]}},
    {"name":"ts mode still refuses value export as ParseError","code":"export const x: number = 1","typescript":true,"compile":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:1:1\n\n> 1 | export const x: number = 1\n    | ^","location":[1,1]}},"execute":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:1:1\n\n> 1 | export const x: number = 1\n    | ^","location":[1,1]},"logs":[]}},
    {"name":"ts mode refuses an export list as it does in js mode","code":"const x = 1\nexport { x }","typescript":true,"compile":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:2:1\n\n  1 | const x = 1\n> 2 | export { x }\n    | ^","location":[2,1]}},"execute":{"ok":false,"error":{"kind":"ParseError","message":"SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:2:1\n\n  1 | const x = 1\n> 2 | export { x }\n    | ^","location":[2,1]},"logs":[]}}
  ]
}
"#;

fn ts_compile() -> CompileOptions {
    CompileOptions::new().typescript(true)
}

fn ts_program() -> ProgramOptions {
    ProgramOptions::new().typescript(true)
}

/// A runtime with the host globals the parity recording's cases reach: `double(n)` and `mod.a`/`mod.b`.
fn make_runtime() -> Runtime {
    Runtime::make().globals(|_| {
        [
            (
                "double",
                HostValue::from(HostFunction::new(|args, _| {
                    let n = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                    HostValue::from(n * 2.0)
                })),
            ),
            (
                "mod",
                HostValue::object([("a", HostValue::from(10.0)), ("b", HostValue::from(20.0))]),
            ),
        ]
    })
}

fn check_error(
    label: &str,
    actual: &Diagnostic,
    expected: &serde_json::Value,
    problems: &mut Vec<String>,
) {
    let kind = expected["kind"].as_str().unwrap_or("");
    if actual.kind.name() != kind {
        problems.push(format!(
            "{label} kind: expected {kind}, got {} ({})",
            actual.kind.name(),
            actual.message_lossy()
        ));
    }
    let location = expected
        .get("location")
        .and_then(|l| Some((l.get(0)?.as_u64()? as u32, l.get(1)?.as_u64()? as u32)));
    if actual.location != location {
        problems.push(format!(
            "{label} location: expected {location:?}, got {:?}",
            actual.location
        ));
    }
    // Unsupported syntax is compiled to a throw the reference writes the same way, message and frame included.
    if actual.kind.name() == "UnsupportedSyntax" {
        let message = expected["message"].as_str().unwrap_or("");
        if actual.message_lossy() != message {
            problems.push(format!(
                "{label} message:\n    expected: {message}\n    actual:   {}",
                actual.message_lossy()
            ));
        }
    }
}

#[test]
fn typescript_parity() {
    let data: serde_json::Value =
        serde_json::from_str(PARITY_JSON).expect("the embedded parity cases parse");
    let cases = data["cases"].as_array().expect("cases").clone();
    assert_eq!(cases.len(), 36, "every parity case is embedded");

    let mut failures = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().expect("a case name");
        let code = case["code"].as_str().expect("case code");
        let typescript = case["typescript"].as_bool().expect("the typescript flag");
        let rt = make_runtime();
        let mut problems = Vec::new();

        // 1. Compiling once carries the mode and reports exactly what the reference does.
        let compiled = rt.compile_with(code, &CompileOptions::new().typescript(typescript));
        match (&compiled, case["compile"]["ok"].as_bool()) {
            (Ok(compiled), Some(true)) => {
                if compiled.is_typescript() != typescript {
                    problems.push(format!(
                        "compiled.is_typescript() is {}, expected {typescript}",
                        compiled.is_typescript()
                    ));
                }
            }
            (Err(d), Some(false)) => {
                check_error("compile", d, &case["compile"]["error"], &mut problems)
            }
            (Ok(_), Some(false)) => problems.push(format!(
                "compile: expected {}, got ok",
                case["compile"]["error"]["kind"]
            )),
            (Err(d), Some(true)) => problems.push(format!(
                "compile: expected ok, got {}: {}",
                d.kind.name(),
                d.message_lossy()
            )),
            _ => problems.push("compile: malformed case".to_owned()),
        }

        // 2. Running from source.
        let outcome = rt.execute_with(code, &ProgramOptions::new().typescript(typescript));
        match (&outcome.result, case["execute"]["ok"].as_bool()) {
            (Ok(value), Some(true)) => {
                if !same(&value.to_json(), &case["execute"]["value"]) {
                    problems.push(format!(
                        "execute value:\n    expected: {}\n    actual:   {}",
                        case["execute"]["value"],
                        value.to_json()
                    ));
                }
            }
            (Err(d), Some(false)) => {
                check_error("execute", d, &case["execute"]["error"], &mut problems)
            }
            (Ok(value), Some(false)) => problems.push(format!(
                "execute: expected {}, got ok {value}",
                case["execute"]["error"]["kind"]
            )),
            (Err(d), Some(true)) => problems.push(format!(
                "execute: expected ok {}, got {}: {}",
                case["execute"]["value"],
                d.kind.name(),
                d.message_lossy()
            )),
            _ => problems.push("execute: malformed case".to_owned()),
        }

        // 3. Running the pre-compiled program gives the same value or the same failure.
        if let Ok(compiled) = &compiled {
            let from_compiled = rt.execute(compiled);
            match (&outcome.result, &from_compiled.result) {
                (Ok(a), Ok(b)) => {
                    if !same(&a.to_json(), &b.to_json()) {
                        problems.push(format!("compiled result differed: {a} vs {b}"));
                    }
                }
                (Err(a), Err(b)) => {
                    if a.kind != b.kind
                        || a.location != b.location
                        || a.message_lossy() != b.message_lossy()
                    {
                        problems.push(format!(
                            "compiled error differed:\n    {}\n    {}",
                            a.message_lossy(),
                            b.message_lossy()
                        ));
                    }
                }
                _ => problems.push("compiled result differed in whether it succeeded".to_owned()),
            }
        }

        if !problems.is_empty() {
            failures.push(format!("{name}:\n  {}", problems.join("\n  ")));
        }
    }

    assert!(
        failures.is_empty(),
        "{} of {} TypeScript parity cases failed:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

// ---------- Compiler edge cases ----------

/// An ambient `enum` inside `declare global` is type space: it is erased, not refused like a runtime enum.
#[test]
fn declare_global_enum_is_erased() {
    let rt = Runtime::make();
    let outcome = rt.execute_with("declare global { enum E { A } }\nreturn 5", &ts_program());
    assert_eq!(
        outcome.json().expect("the ambient enum is erased"),
        json!(5)
    );

    let compiled = rt
        .compile_with("declare global { enum E { A } }\nreturn 5", &ts_compile())
        .expect("an ambient enum compiles");
    assert!(compiled.is_typescript());
}

/// `declare const` declares a type-space value: it is neither constant-folded nor bound over a host global.
#[test]
fn declare_const_does_not_fold_or_shadow_host_globals() {
    let rt = make_runtime();
    let outcome = rt.execute_with(
        "declare const x = 1\ndeclare const double = 99\nreturn [typeof x, double(21)]",
        &ts_program(),
    );
    assert_eq!(
        outcome.json().expect("declare const is erased"),
        json!(["undefined", 42])
    );
}

/// Declaration merging must not turn a type-only `interface` into a reason to hoist the `const` that shares its name.
#[test]
fn declaration_merging_preserves_tdz() {
    let rt = Runtime::make();
    let diagnostic = rt
        .execute_with("interface x {}\nconst x = x\nreturn x", &ts_program())
        .result
        .expect_err("reading x in its own initializer is a TDZ");
    assert_eq!(diagnostic.kind, DiagnosticKind::ExecutionFailure);
    let message = diagnostic.message_lossy();
    assert!(message.contains("ReferenceError"), "{message}");
    assert!(message.contains("before initialization"), "{message}");
}

/// An overloaded function is hoisted, but the `const` its body reads still sits in its TDZ until it runs.
#[test]
fn hoisted_overloaded_function_keeps_const_tdz() {
    let rt = Runtime::make();
    let before = rt
        .execute_with(
            "function read(): number;\nfunction read(): number { return value }\nconst early = read()\nconst value = 7\nreturn early",
            &ts_program(),
        )
        .result
        .expect_err("read() before value is initialized is a TDZ");
    assert_eq!(before.kind, DiagnosticKind::ExecutionFailure);
    let message = before.message_lossy();
    assert!(message.contains("ReferenceError"), "{message}");
    assert!(message.contains("before initialization"), "{message}");

    let after = rt
        .execute_with(
            "function read(): number;\nfunction read(): number { return value }\nconst value = 7\nreturn read()",
            &ts_program(),
        )
        .json()
        .expect("read() after value is initialized");
    assert_eq!(after, json!(7));
}

/// Constant folding sees through `as`, `satisfies` and `!` to the literal under them.
#[test]
fn constant_folding_through_type_operators() {
    let rt = Runtime::make();
    let value = rt
        .execute_with(
            "const N: number = 10 as number\nconst M = (5 as number)!\nreturn N + (5 satisfies number) + M - 5",
            &ts_program(),
        )
        .json()
        .expect("the type operators are erased");
    assert_eq!(value, json!(15));
}

/// A named import whose specifiers are all `type` is erased whole: nothing asks for the module at run time.
#[test]
fn all_type_named_import_is_erased() {
    let rt = Runtime::make();
    let value = rt
        .execute_with(
            "import { type Foo } from \"does-not-exist\"\nreturn 7",
            &ts_program(),
        )
        .json()
        .expect("the type-only import runs nothing");
    assert_eq!(value, json!(7));
}

/// TypeScript syntax is opt-in: the default compile paths refuse it, and `CompileOptions` accepts it.
#[test]
fn default_compilation_rejects_typescript() {
    let rt = Runtime::make();
    let code = "const x: number = 1";

    assert_eq!(
        rt.compile(code).expect_err("plain compile").kind,
        DiagnosticKind::ParseError
    );
    assert_eq!(
        rt.compile_module(code, "plain.js")
            .expect_err("plain module compile")
            .kind,
        DiagnosticKind::ParseError
    );
    assert_eq!(
        rt.compile_with(code, &CompileOptions::new())
            .expect_err("compile_with without TypeScript")
            .kind,
        DiagnosticKind::ParseError
    );
    assert_eq!(
        rt.compile_module_with(code, "plain.js", &CompileOptions::new())
            .expect_err("compile_module_with without TypeScript")
            .kind,
        DiagnosticKind::ParseError
    );

    let compiled = rt
        .compile_with(code, &ts_compile())
        .expect("compile_with TypeScript accepts it");
    assert!(compiled.is_typescript());
    let module = rt
        .compile_module_with(code, "mod.ts", &ts_compile())
        .expect("compile_module_with TypeScript accepts it");
    assert!(module.is_typescript());
    assert_eq!(module.name(), "mod.ts");
}

// ---------- `compile_module_with` ----------

const RICH_TS_MODULE: &str = r#"
import type { Missing } from "not-there"
interface Point { x: number; y: number }
type Pair<T> = [T, T]
export interface Exported { id: number }
export type Alias = string
export declare const ambient: number

function id<T>(value: T): T { return value }
function over(a: number): number
function over(a: string): string
function over(a: number | string): number | string { return typeof a === "number" ? a + 1 : a + "!" }

abstract class Base {
  public abstract value(): number
}
class Impl extends Base {
  private readonly n: number = 4
  public static tag: string = "impl"
  constructor(n?: number) {
    super()
    if (n !== undefined) this.n = n
  }
  public override value(): number { return this.n }
}

const p: Point = { x: 1, y: 2 } satisfies Point
const maybe: number | null = 3
const sure = maybe!
const pair: Pair<number> = [id<number>(p.x), over(2 as number)]
const impl = new Impl()
const label = (impl.value() satisfies number) + (Impl.tag as string).length

return {
  over: [over(1), over("a")],
  p: [p.x, p.y],
  pair,
  sure,
  value: impl.value(),
  label,
}
"#;

#[test]
fn compile_module_with_accepts_erasable_typescript() {
    let rt = Runtime::make();
    let module = rt
        .compile_module_with(RICH_TS_MODULE, "rich.ts", &ts_compile())
        .unwrap_or_else(|e| panic!("rich.ts: {}", e.message_lossy()));
    assert!(module.is_typescript());
    assert_eq!(module.name(), "rich.ts");
    assert_eq!(module.code(), RICH_TS_MODULE);

    let (mut session, init) = rt.session("return {};", &ProgramOptions::new());
    init.json().expect("the session starts");
    assert_eq!(
        session
            .eval_compiled(&module)
            .json()
            .expect("the module runs"),
        json!({
            "over": [2, "a!"],
            "p": [1, 2],
            "pair": [1, 3],
            "sure": 3,
            "value": 4,
            "label": 8,
        })
    );
}

/// Declarations that erase after the final expression leave that expression's value alone.
#[test]
fn compile_module_with_returns_the_final_expression_before_trailing_types() {
    let rt = Runtime::make();
    let source =
        "const value: number = 5\nvalue\ntype Trailing = number\ninterface AlsoTrailing {}";
    let module = rt
        .compile_module_with(source, "trailing.ts", &ts_compile())
        .expect("the trailing declarations are erased");
    let (mut session, init) = rt.session("return {};", &ProgramOptions::new());
    init.json().expect("the session starts");
    assert_eq!(
        session
            .eval_compiled(&module)
            .json()
            .expect("the module runs"),
        json!(5)
    );
}

/// TypeScript that has a runtime shape is refused from a module too, with the reference's exact position.
#[test]
fn compile_module_with_rejects_non_erasable_typescript() {
    let rt = Runtime::make();
    let cases: [(&str, &str, (u32, u32)); 7] = [
        ("enum", "const a = 1\nenum Color { Red, Green }", (2, 1)),
        (
            "namespace",
            "const a = 1\nnamespace N { export const x = 1 }",
            (2, 1),
        ),
        (
            "parameter property",
            "class A {\n  constructor(x: number, private readonly y: string = \"a\") {}\n}",
            (2, 26),
        ),
        ("decorator", "const a = 1\n@dec\nclass A {}", (2, 1)),
        (
            "import equals",
            "const a = 1\nimport fs = require(\"fs\")",
            (2, 1),
        ),
        ("export equals", "const x = 1\nexport = x", (2, 1)),
        (
            "angle assertion",
            "const x = 1\nconst y = <number>x",
            (2, 11),
        ),
    ];
    for (name, code, location) in cases {
        let diagnostic = rt
            .compile_module_with(code, "reject.ts", &ts_compile())
            .err()
            .unwrap_or_else(|| panic!("{name} must be rejected"));
        assert_eq!(
            diagnostic.kind,
            DiagnosticKind::UnsupportedSyntax,
            "{name}: {}",
            diagnostic.message_lossy()
        );
        assert_eq!(
            diagnostic.location,
            Some(location),
            "{name}: {}",
            diagnostic.message_lossy()
        );
    }
}

// ---------- Sessions, live sessions and boot images ----------

const COUNTER_TS: &str = "let count: number = 0\nfunction step(delta: number): number {\n  count += delta\n  return count\n}\nreturn { step }";

#[test]
fn session_evals_a_typescript_module() {
    let base = Runtime::make();
    let module = base
        .compile_module_with(COUNTER_TS, "counter.ts", &ts_compile())
        .expect("the counter compiles");
    let answer = base
        .compile_module_with(
            "const answer: number = 42\nreturn answer",
            "answer.ts",
            &ts_compile(),
        )
        .expect("the answer compiles");

    let counter = module.clone();
    let rt = Runtime::make().globals(move |_| {
        let counter = counter.clone();
        [(
            "loadCounter",
            HostValue::Function(HostFunction::direct(move |ctx, _| {
                ctx.eval_compiled(&counter)
            })),
        )]
    });

    let (mut session, init) = rt.session(
        "const c = loadCounter()\nreturn { step: (n) => c.step(n) }",
        &ProgramOptions::new(),
    );
    init.json().expect("the session starts");

    // `Session::eval_compiled` runs a TypeScript module in the session and gives its value back.
    assert_eq!(
        session
            .eval_compiled(&answer)
            .json()
            .expect("Session::eval_compiled"),
        json!(42)
    );
    assert!(session.eval_compiled(&module).result.is_ok());
    // And `Session::call` reaches the functions of a TypeScript module the program loaded.
    assert_eq!(
        session
            .call("step", &[Data::from(json!(3))])
            .json()
            .unwrap(),
        json!(3)
    );
    assert_eq!(
        session
            .call("step", &[Data::from(json!(4))])
            .json()
            .unwrap(),
        json!(7)
    );
}

#[test]
fn live_session_evals_and_enters_a_typescript_module() {
    let rt =
        Runtime::make().globals(|_| [("tsBox", HostValue::object([] as [(&str, HostValue); 0]))]);
    let module = rt
        .compile_module_with(
            "tsBox.step = function step(n: number): number { return n * 3 }\nreturn 1",
            "live.ts",
            &ts_compile(),
        )
        .expect("the live module compiles");

    let mut live = rt
        .live_session("undefined;", &ProgramOptions::new())
        .expect("the live session starts");
    assert_eq!(
        live.eval_compiled(&module)
            .json()
            .expect("LiveSession::eval_compiled"),
        json!(1)
    );
    let tripled = live
        .enter(|ctx| {
            let b = ctx.get_global("tsBox").unwrap();
            let step = ctx.get(b, "step").unwrap();
            ctx.call(step, b, &[Val::num(4.0)])
                .unwrap()
                .as_f64()
                .unwrap()
        })
        .expect("LiveSession::enter");
    assert_eq!(tripled, 12.0);
}

const BOOT_TS: &str = "interface BootModule { version: number; tsTriple: (n: number) => number }\nconst version: number = 3\nfunction tsTriple(n: number): number { return n * 3 }\nreturn { version, tsTriple }";

#[test]
fn boot_modules_from_a_typescript_module_serve_js_and_ts_programs() {
    let base = Runtime::make();
    let boot = base
        .compile_module_with(BOOT_TS, "boot.ts", &ts_compile())
        .expect("the boot module compiles");
    assert!(boot.is_typescript());
    let rt = Runtime::make().boot_modules([boot]);

    assert_eq!(
        rt.execute("return [version, tsTriple(2)]").json().unwrap(),
        json!([3, 6])
    );
    assert_eq!(
        rt.execute_with(
            "const x: number = tsTriple(2)\nreturn [version, x]",
            &ts_program()
        )
        .json()
        .unwrap(),
        json!([3, 6])
    );
}

struct TsExtension {
    boot: CompiledModule,
}

impl Extension for TsExtension {
    fn boot_modules(&self) -> Vec<CompiledModule> {
        vec![self.boot.clone()]
    }
}

#[test]
fn an_extension_contributes_typescript_boot_modules() {
    let base = Runtime::make();
    let boot = base
        .compile_module_with(
            "const fromExt: number = 11\nfunction extFn(n: number): number { return n + fromExt }\nreturn { fromExt, extFn }",
            "ext.ts",
            &ts_compile(),
        )
        .expect("the extension's boot module compiles");
    let rt = Runtime::make().extension(TsExtension { boot });

    assert_eq!(rt.execute("return extFn(1)").json().unwrap(), json!(12));
    assert_eq!(
        rt.execute_with("const n: number = fromExt\nreturn extFn(n)", &ts_program())
            .json()
            .unwrap(),
        json!(22)
    );
}

// ---------- Compiled module bytes ----------

const DURABLE_TS: &str = "let total: number = 100\nfunction step(delta: number): number {\n  total += delta\n  return total\n}\nreturn { step }";

fn module_runtime(module: CompiledModule) -> Runtime {
    Runtime::make().globals(move |_| {
        let module = module.clone();
        [(
            "loadDurableTs",
            HostValue::Function(HostFunction::direct(move |ctx, _| {
                ctx.eval_compiled(&module)
            })),
        )]
    })
}

#[test]
fn compiled_typescript_module_round_trips_through_bytes_and_a_session() {
    let base = Runtime::make();
    let module = base
        .compile_module_with(DURABLE_TS, "durable.ts", &ts_compile())
        .expect("the module compiles");
    assert!(module.is_typescript());

    let bytes = module.to_bytes();
    let decoded = CompiledModule::from_bytes(&bytes).expect("the bytes read back");
    assert!(decoded.is_typescript());
    assert_eq!(decoded.name(), module.name());
    assert_eq!(decoded.code(), module.code());

    let rt = module_runtime(decoded.clone());
    let (mut session, init) = rt.session(
        "const d = loadDurableTs()\nreturn { step: (n) => d.step(n) }",
        &ProgramOptions::new(),
    );
    init.json().expect("the session starts");

    // The decoded module runs through `Session::eval_compiled` and through the loaded binding.
    assert!(session.eval_compiled(&decoded).result.is_ok());
    assert_eq!(
        session
            .call("step", &[Data::from(json!(5))])
            .json()
            .unwrap(),
        json!(105)
    );

    // Save the session, serialize it, read it back and restore it in a fresh runtime built the same way.
    let saved = session.save().expect("the session saves");
    let snapshot = from_bytes(&to_bytes(&saved)).expect("the snapshot reads back");
    let mut restored = module_runtime(decoded)
        .restore_session(&snapshot)
        .expect("the session restores");
    assert_eq!(
        restored
            .call("step", &[Data::from(json!(1))])
            .json()
            .unwrap(),
        json!(106)
    );
}

// ---------- Durability & snapshot backwards compatibility ----------

/// A runtime whose `step(n)` doubles `n` and, at `n == 2`, signals `started` and waits forever so the run suspends.
fn step_runtime(started: Option<mpsc::Sender<()>>, boot: Vec<CompiledModule>) -> Runtime {
    let started = Arc::new(Mutex::new(started));
    Runtime::make()
        .globals(move |_| {
            let started = started.clone();
            [(
                "step",
                HostValue::Function(
                    HostFunction::new_async(move |args, _| {
                        let n = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                        let started = started.clone();
                        async move {
                            if n == 2.0 {
                                let send = started.lock().unwrap().take();
                                if let Some(send) = send {
                                    let _ = send.send(());
                                    std::future::pending::<()>().await;
                                }
                            }
                            Ok(HostValue::from(n * 10.0))
                        }
                    })
                    .idempotent(),
                ),
            )]
        })
        .boot_modules(boot)
}

/// Runs `code` until `step(2)` blocks, then suspends it from another thread and returns its state.
fn suspend_program(
    rt: Runtime,
    code: &str,
    options: &ProgramOptions,
    ready: mpsc::Receiver<()>,
) -> Snapshot {
    let program = rt.program(code, options);
    let suspender = program.suspender();
    let handle = thread::spawn(move || {
        ready.recv().expect("the run reaches step(2)");
        suspender.suspend(None)
    });
    let outcome = program.run_resumable().expect("the run is not interrupted");
    let suspended = handle
        .join()
        .expect("the suspender's thread")
        .expect("the run suspends");
    assert!(
        matches!(outcome, RunOutcome::Suspended(_)),
        "run_resumable must report the suspension too"
    );
    let RunOutcome::Suspended(suspended) = suspended else {
        panic!("the suspender reported a finished run");
    };
    suspended.state
}

#[test]
fn typescript_suspend_and_resume() {
    let code = r#"
      declare const step: (n: number) => Promise<number>
      interface Acc { total: number }
      const acc: Acc = { total: 0 }
      for (const n of [1, 2, 3] as readonly number[]) {
        acc.total += await step(n)
      }
      return acc.total
    "#;

    let (started, ready) = mpsc::channel();
    let state = suspend_program(
        step_runtime(Some(started), Vec::new()),
        code,
        &ts_program(),
        ready,
    );
    // The saved header says the source is TypeScript, so a resume recompiles it as TypeScript.
    assert_eq!(state.0["header"]["source"]["typescript"], json!(true));

    let finished = step_runtime(None, Vec::new())
        .resume(&from_bytes(&to_bytes(&state)).expect("the state reads back"))
        .expect("the state resumes")
        .run()
        .expect("the run finishes");
    assert_eq!(finished.json().unwrap(), json!(60));
}

/// Plain JavaScript snapshots stay exactly as they were: no `typescript` in the header, and two-element sources.
#[test]
fn js_snapshot_omits_typescript_fields() {
    // A suspended plain JavaScript program.
    let (started, ready) = mpsc::channel();
    let state = suspend_program(
        step_runtime(Some(started), Vec::new()),
        "return await step(2)",
        &ProgramOptions::new(),
        ready,
    );
    assert!(state.0["header"]["source"].get("typescript").is_none());
    let finished = step_runtime(None, Vec::new())
        .resume(&from_bytes(&to_bytes(&state)).expect("the state reads back"))
        .expect("the state resumes")
        .run()
        .expect("the run finishes");
    assert_eq!(finished.json().unwrap(), json!(20));

    // A plain JavaScript session with a loaded plain JavaScript module.
    let rt = Runtime::make();
    let module = rt
        .compile_module("const n = 7; return { n };", "plain.js")
        .expect("the plain module compiles");
    let (mut session, init) = rt.session("return { ping: () => 1 };", &ProgramOptions::new());
    init.json().expect("the session starts");
    assert_eq!(
        session
            .eval_compiled(&module)
            .json()
            .expect("the module runs"),
        json!({ "n": 7 })
    );
    let saved = session.save().expect("the session saves");
    assert!(saved.0["header"]["source"].get("typescript").is_none());
    let sources = saved.0["state"]["modules"]["sources"]
        .as_array()
        .expect("the session records its module sources");
    assert_eq!(sources.len(), 1);
    let entry = sources[0].as_array().expect("a source is an array");
    assert_eq!(entry.len(), 2, "a JS module's source is [name, code]");
    assert_eq!(entry[0], json!("plain.js"));
    assert_eq!(entry[1], json!("const n = 7; return { n };"));
}

const MIXED_TS_SRC: &str = "let count: number = 0\nfunction inc(step: number): number {\n  count += step\n  return count\n}\nreturn { inc }";
const MIXED_JS_SRC: &str =
    "let count = 100;\nfunction inc(step) {\n  count += step;\n  return count;\n}\nreturn { inc };";

fn mixed_runtime(ts_module: CompiledModule, js_module: CompiledModule) -> Runtime {
    Runtime::make().globals(move |_| {
        let ts = ts_module.clone();
        let js = js_module.clone();
        [
            (
                "loadTs",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&ts))),
            ),
            (
                "loadJs",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&js))),
            ),
        ]
    })
}

const MIXED_MAIN_TS: &str = "const ts = loadTs()\nconst js = loadJs()\nreturn {\n  tsInc: (n: number) => ts.inc(n),\n  jsInc: (n: number) => js.inc(n),\n  ping: () => \"pong\",\n}";

#[test]
fn ts_session_save_and_restore_with_mixed_modules() {
    let base = Runtime::make();
    let ts_module = base
        .compile_module_with(MIXED_TS_SRC, "mixed.ts", &ts_compile())
        .expect("the TS module compiles");
    let js_module = base
        .compile_module(MIXED_JS_SRC, "mixed.js")
        .expect("the JS module compiles");

    let (mut session, init) =
        mixed_runtime(ts_module.clone(), js_module.clone()).session(MIXED_MAIN_TS, &ts_program());
    init.json().expect("the session starts");
    assert_eq!(
        session
            .call("tsInc", &[Data::from(json!(1))])
            .json()
            .unwrap(),
        json!(1)
    );
    assert_eq!(
        session
            .call("jsInc", &[Data::from(json!(1))])
            .json()
            .unwrap(),
        json!(101)
    );

    let saved = session.save().expect("the session saves");
    let sources = saved.0["state"]["modules"]["sources"]
        .as_array()
        .expect("the session records its module sources");
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0], json!(["mixed.ts", MIXED_TS_SRC, true]));
    assert_eq!(sources[1], json!(["mixed.js", MIXED_JS_SRC]));
    assert_eq!(sources[1].as_array().unwrap().len(), 2);

    let mut restored = mixed_runtime(ts_module, js_module)
        .restore_session(&from_bytes(&to_bytes(&saved)).expect("the snapshot reads back"))
        .expect("the session restores");
    assert_eq!(
        restored
            .call("tsInc", &[Data::from(json!(1))])
            .json()
            .unwrap(),
        json!(2)
    );
    assert_eq!(
        restored
            .call("jsInc", &[Data::from(json!(1))])
            .json()
            .unwrap(),
        json!(102)
    );
    assert_eq!(restored.call("ping", &[]).json().unwrap(), json!("pong"));
}

#[test]
fn ts_program_suspend_resume_with_ts_boot_module() {
    let base = Runtime::make();
    let boot = base
        .compile_module_with(
            "function tsScale(n: number): number { return n * 2 }\nreturn { tsScale }",
            "scale.ts",
            &ts_compile(),
        )
        .expect("the boot module compiles");

    let code = r#"
      declare const step: (n: number) => Promise<number>
      let total: number = 0
      for (const n of [1, 2, 3] as number[]) total += await step(n)
      return tsScale(total)
    "#;

    let (started, ready) = mpsc::channel();
    let state = suspend_program(
        step_runtime(Some(started), vec![boot.clone()]),
        code,
        &ts_program(),
        ready,
    );
    assert_eq!(state.0["header"]["source"]["typescript"], json!(true));

    let finished = step_runtime(None, vec![boot])
        .resume(&from_bytes(&to_bytes(&state)).expect("the state reads back"))
        .expect("the state resumes")
        .run()
        .expect("the run finishes");
    assert_eq!(finished.json().unwrap(), json!(120));
}

/// The state's own FNV-1a hash, as `snapshot.rs` writes it into `header.state`, so a tamper test can re-sign it.
fn state_hash(state: &serde_json::Value) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in serde_json::to_vec(state).expect("the state serializes") {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[test]
fn snapshot_rejects_invalid_typescript_flags() {
    let rt = Runtime::make();
    let module = rt
        .compile_module_with(
            "const answer: number = 42\nreturn { answer }",
            "tamper.ts",
            &ts_compile(),
        )
        .expect("the module compiles");
    let main = "const ok: () => number = () => 1\nreturn { ok }";
    let (mut session, init) = rt.session(main, &ts_program());
    init.json().expect("the session starts");
    assert_eq!(
        session
            .eval_compiled(&module)
            .json()
            .expect("the module runs"),
        json!({ "answer": 42 })
    );
    let saved = session.save().expect("the session saves");

    // The run remembered that both its program and its module were TypeScript.
    assert_eq!(saved.0["header"]["source"]["typescript"], json!(true));
    assert_eq!(
        saved.0["state"]["modules"]["sources"][0][2],
        json!(true),
        "a TypeScript module's source is [name, code, true]"
    );

    // A header flag that is not a boolean is refused.
    for bad in [json!(1), json!("yes"), json!(null)] {
        let mut tampered = saved.clone();
        tampered.0["header"]["source"]["typescript"] = bad;
        assert!(
            rt.restore_session(&tampered).is_err(),
            "a non-boolean header flag must be refused"
        );
    }

    // A module source with no code is refused.
    let mut short = saved.clone();
    short.0["state"]["modules"]["sources"][0]
        .as_array_mut()
        .expect("a source is an array")
        .truncate(1);
    short.0["header"]["state"] = json!(state_hash(&short.0["state"]));
    assert!(
        rt.restore_session(&short).is_err(),
        "a module source without its code must be refused"
    );

    // A module source whose third element is not a boolean is refused.
    let mut bad_flag = saved.clone();
    bad_flag.0["state"]["modules"]["sources"][0][2] = json!(1);
    bad_flag.0["header"]["state"] = json!(state_hash(&bad_flag.0["state"]));
    assert!(
        rt.restore_session(&bad_flag).is_err(),
        "a non-boolean module flag must be refused"
    );
}

// ---------- Nesting ----------

/// A TypeScript source is parsed on a thread with the stack its nesting needs. Each of these nests 500 deep where
/// reading it as JavaScript sees no nesting at all; it may compile or not, but it must return.
#[test]
fn typescript_nesting_does_not_overflow_the_stack() {
    let rt = Runtime::make();
    for (head, open, close) in [
        ("type X = ", "A<0, ", ">"),
        ("type X = ", "keyof\n", ""),
        ("type X = ", "A extends\nB ? C :\n", ""),
        ("x = ", "<T,>(a: T) => ", ""),
        ("x = ", "f<A, B>(", ")"),
        ("x = ", "a<b> / [", "] / 1"),
        ("x = ", "a! / [", "] / 1"),
        ("x = ", "1 as\nunknown as\n", ""),
    ] {
        let code = format!("{head}{}1{}", open.repeat(500), close.repeat(500));
        let _ = rt.compile_with(&code, &ts_compile());
        let _ = rt.compile_module_with(&code, "nested.ts", &ts_compile());
    }
    // Deep type nesting past MAX_NESTING must also return without overflowing the stack.
    let deep_type = format!("type X = {}1{}", "A<".repeat(2500), ">".repeat(2500));
    let _ = rt.compile_with(&deep_type, &ts_compile());
}

#[test]
fn wrapped_callee_preserves_name_in_errors_and_named_eval_and_edge_semantics() {
    let rt = Runtime::make();

    // TS-wrapped callees keep their callee name in TypeError messages.
    let err = rt
        .execute_with("const o = { m: 1 };\n(o.m as any)()", &ts_program())
        .result
        .expect_err("calling non-function");
    assert!(
        err.message_lossy().contains("o.m"),
        "expected callee name in message, got: {}",
        err.message_lossy()
    );
    let err_new = rt
        .execute_with("const X = 1\nnew (X as any)()", &ts_program())
        .result
        .expect_err("constructing non-constructor");
    assert!(
        err_new.message_lossy().contains("X"),
        "expected constructor name in message, got: {}",
        err_new.message_lossy()
    );

    // super.m!(), delete o?.k!, typeof (undeclared as any), NamedEvaluation through `as`, readonly mutability.
    let code = r#"
      class Base {
        m(): number { return 10 }
      }
      class Sub extends Base {
        readonly x: number = 1
        run(): number {
          (this as any).x = 2
          return super.m!() + this.x
        }
      }
      const o: { k?: number } | null = { k: 5 }
      const delOk = delete o?.k!
      const t = typeof (totallyUndeclared as any)
      const fn1 = (() => 1) as any
      const Cls1 = (class {}) as any
      return [new Sub().run(), delOk, "k" in o, t, fn1.name, Cls1.name]
    "#;
    let out = rt.execute_with(code, &ts_program());
    assert_eq!(
        out.json().expect("edge semantics ok"),
        json!([12, true, false, "undefined", "fn1", "Cls1"])
    );

    // Directive inside namespace is rejected as non-type-only; value exports remain rejected.
    for (src, expected_kind) in [
        (
            "namespace N { \"use strict\" }",
            DiagnosticKind::UnsupportedSyntax,
        ),
        (
            "const b = 1\nexport { type A, b }",
            DiagnosticKind::ParseError,
        ),
        ("export default 1", DiagnosticKind::ParseError),
    ] {
        let diag = rt
            .compile_with(src, &ts_compile())
            .expect_err(&format!("expected error for: {src}"));
        assert_eq!(diag.kind, expected_kind, "{src}: {}", diag.message_lossy());
    }
}

// ---------- Erasable TypeScript review parity ----------

#[test]
fn export_default_interface_is_erased() {
    let rt = Runtime::make();
    let code = "export default interface A { x: number }\nreturn 7";
    let compiled = rt
        .compile_with(code, &ts_compile())
        .expect("export default interface compiles");
    assert!(compiled.is_typescript());
    assert_eq!(
        rt.execute_with(code, &ts_program())
            .json()
            .expect("export default interface runs"),
        json!(7)
    );
    let module = rt
        .compile_module_with(
            "export default interface A { x: number }\nreturn 1",
            "default-interface.ts",
            &ts_compile(),
        )
        .expect("export default interface compiles as a module");
    let (mut session, init) = rt.session("return {};", &ProgramOptions::new());
    init.json().expect("the session starts");
    assert_eq!(
        session.eval_compiled(&module).json().expect("runs"),
        json!(1)
    );
    for nested in [
        "function f() { export default interface A {} return 2 }\nreturn f()",
        "{ export default interface A {} }\nreturn 2",
    ] {
        let diag = rt.compile_with(nested, &ts_compile()).expect_err(&format!(
            "must reject nested export default interface: {nested}"
        ));
        assert_eq!(diag.kind, DiagnosticKind::ParseError, "{nested}");
    }
}

#[test]
fn non_erasable_namespace_bodies_are_rejected() {
    let rt = Runtime::make();
    let rejected = [
        "namespace X { ; }",
        "namespace X { export type T = number; ; }",
        "namespace X { declare const x: number }",
        "namespace X { export declare const x: number }",
        "namespace X { declare function f(): void }",
        "namespace X { declare class C {} }",
        "namespace X { declare enum E { A } }",
        "namespace Outer { namespace Inner { declare const x: number } }",
        "namespace Outer { namespace Inner { ; } }",
        "namespace X { declare namespace Y { const x: number } }",
        "namespace X { declare global { var g: number } }",
        "namespace X { declare module \"m\"; }",
        "namespace X { declare module \"m\" }",
        "namespace X { module \"m\" {} }",
        "namespace X { export type { A } }",
        "namespace X { export type * from \"m\" }",
        "namespace X { export { type A } }",
        "namespace X { export { type A } from \"m\" }",
        "namespace X { import { type A } from \"m\" }",
        "namespace X { import A from \"m\" }",
        "module \"m\" {}",
    ];
    for code in rejected {
        let diag = rt
            .compile_with(code, &ts_compile())
            .expect_err(&format!("must reject: {code}"));
        assert_eq!(
            diag.kind,
            DiagnosticKind::UnsupportedSyntax,
            "{code}: {}",
            diag.message_lossy()
        );
    }
    let erased = [
        "namespace X {}",
        "namespace X { export type T = number; export interface I { x: T } }",
        "namespace X { declare type T = number; declare interface I {} }",
        "namespace X { export declare type T = number; export declare interface I {} }",
        "namespace X { namespace Y { export type T = number } }",
        "namespace X { declare namespace Y { type T = number } }",
        "namespace X { import type { A } from \"m\" }",
        "namespace X { declare const enum E { A } }",
        "namespace X { export declare const enum E { A } }",
        "namespace X { declare namespace Y { const enum E { A } } }",
        "namespace X { declare namespace Y { namespace Z { const enum E { A } } } }",
        "namespace X { declare global {} }",
        "namespace X { declare global { interface Foo {} } }",
        "namespace X { declare module \"m\" {} }",
        "namespace X { declare module \"m\" { export type T = number } }",
        "namespace X { declare namespace Y { module \"m\" {} } }",
        "declare namespace N { const x: number }",
        "declare module \"m\";",
    ];
    for code in erased {
        let src = format!("{code}\nreturn 3");
        rt.compile_with(&src, &ts_compile())
            .unwrap_or_else(|e| panic!("must compile: {code}: {}", e.message_lossy()));
        assert_eq!(
            rt.execute_with(&src, &ts_program())
                .json()
                .unwrap_or_else(|e| panic!("must run: {code}: {}", e.message_lossy())),
            json!(3),
            "{code}"
        );
    }
}

#[test]
fn use_strict_after_erased_declarations_enables_strict_mode() {
    let rt = Runtime::make();
    let strict_errors = [
        "type X = number\n\"use strict\"\nreturn 010",
        "interface I {}\n\"use strict\"\nreturn 010",
        "declare const x: number\n\"use strict\"\nreturn 010",
        "namespace N { type T = number }\n\"use strict\"\nreturn 010",
        "import type { A } from \"m\"\n\"use strict\"\nreturn 010",
        "export default interface A {}\n\"use strict\"\nreturn 010",
        "function f(): void;\n\"use strict\"\nreturn 010",
        "function g() {\nfunction f(): void;\n\"use strict\";\nreturn 010\n}\ng()",
        "function f() { type X = number; \"use strict\"; return 010 }\nf()",
        "const f = () => { type X = number; \"use strict\"; return 010 }\nf()",
        "function* f() { type X = number; \"use strict\"; return 010 }\nf().next().value",
        "const o = { m() { type X = number; \"use strict\"; return 010 } }\no.m()",
        "class A { m() { type X = number; \"use strict\"; return 010 } }\nnew A().m()",
        "\"\\01\"\ntype X = 1\n\"use strict\"\nvar a = 1",
        "function f() { \"\\01\"; type X = 1; \"use strict\"; }\nf()",
        "type X = number\n\"use strict\"\nfunction f(a, a) { return a }\nreturn f(1, 2)",
        "function f(a, a) { type X = number; \"use strict\"; return a }\nf(1, 2)",
        "type X = number\n\"use strict\"\nwith ({}) {}",
    ];
    for code in strict_errors {
        let diag = rt
            .compile_with(code, &ts_compile())
            .expect_err(&format!("must be a strict-mode error: {code}"));
        assert_eq!(
            diag.kind,
            DiagnosticKind::ParseError,
            "{code}: {}",
            diag.message_lossy()
        );
    }
    let sloppy = [
        ("const x = 1\n\"use strict\"\nreturn 010", 8),
        (
            "function f() { const x = 1; \"use strict\"; return 010 }\nf()",
            8,
        ),
        ("\"use strict\" as string\nreturn 010", 8),
        ("\"use strict\"!\nreturn 010", 8),
        ("\"use strict\" satisfies string\nreturn 010", 8),
        ("type X = 1\n\"use strict\"\nreturn 7", 7),
        (
            "async function f(): Promise<void>;\n\"use strict\";\nreturn 7",
            7,
        ),
    ];
    for (code, expected) in sloppy {
        assert_eq!(
            rt.execute_with(code, &ts_program())
                .json()
                .unwrap_or_else(|e| panic!("{code}: {}", e.message_lossy())),
            json!(expected),
            "{code}"
        );
    }
}
