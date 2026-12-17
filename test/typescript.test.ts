import { describe, expect, test } from "bun:test"
import { Effect } from "effect"
import {
  type Diagnostic,
  fromBytes,
  Host,
  parseProgram,
  Runtime,
  SnapshotError,
  toBytes,
} from "../src/index.js"
import { Host as EffectHost, Runtime as EffectRuntime } from "../src/effect/index.js"

type ParityCase = {
  readonly name: string
  readonly code: string
  readonly typescript: boolean
  readonly compile: unknown
  readonly execute: unknown
}

const PARITY_CASES: ReadonlyArray<ParityCase> = [
  {
    "name": "var annotations and definite assignment",
    "code": "const x: number = 1\nlet y: string = \"hi\"\nlet z!: boolean\nz = true\nvar w: number | null = null\nconst { a, b = 2 }: { a: number; b?: number } = { a: 5 }\nconst [first, second]: [string, number] = [\"k\", 9]\nreturn [x, y, z, w, a, b, first, second]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        1,
        "hi",
        true,
        null,
        5,
        2,
        "k",
        9
      ],
      "logs": []
    }
  },
  {
    "name": "interface, type aliases, and type/value name merging",
    "code": "interface Base { id: number }\ninterface User<T> extends Base {\n  readonly name: string\n  meta?: T\n  (x: number): string\n  new (x: number): object\n  [key: string]: unknown\n}\ntype ID = string | number\ntype Mapped<T> = { -readonly [K in keyof T as `get_${string & K}`]-?: T[K] extends number ? string : boolean }\ntype Tuple = [first: number, second?: string, ...rest: boolean[]]\nconst obj = { a: 1, b: \"x\" }\ntype Key = keyof typeof obj\nconst k: Key = \"a\"\nconst u: Pick<User<ID>, \"id\" | \"name\"> = { id: 1, name: \"ada\" }\ntype Inferred<T> = T extends infer Q extends string ? Q : never\ntype Merged = { a: number }\nconst Merged = 42\ninterface Bar { x: number }\nclass Bar { x = 7 }\nreturn [k, u, Merged, new Bar().x]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        "a",
        {
          "id": 1,
          "name": "ada"
        },
        42,
        7
      ],
      "logs": []
    }
  },
  {
    "name": "as and satisfies expressions and precedence",
    "code": "const o = { a: 1 as number, b: \"x\" } satisfies Record<string, unknown>\nconst sum = (o.a as number) + 1\nconst sum2 = 1 + 2 as number\nconst eq = o.a as number === 1\nconst cmp1 = o.a as number < 2\nconst cmp2 = 0 < o.a as number\nconst chained = o.a as unknown as number\nconst lit = { x: 1, y: [2, 3] } as const\nlet target: unknown = 0\n;(target as any) = 5\ntarget as any = 7\nreturn [sum, sum2, eq, cmp1, cmp2, chained, lit.x, target]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        2,
        3,
        true,
        true,
        true,
        1,
        1,
        7
      ],
      "logs": []
    }
  },
  {
    "name": "non-null assertions in expressions chains calls and assignments",
    "code": "const o: { f?: (x: number) => number; n?: { v: number }; k?: number } = {\n  v: 100,\n  f(this: { v?: number }, x: number): number { return (this.v ?? 0) + x },\n  n: { v: 5 },\n  k: 1,\n} as any\nconst a = o.f!(3)\nconst b = o.n!.v\nconst c = o?.n!.v\nconst d = o.n!!.v\nlet x: number | null = 1\nx! = 2\nx!++\nconst obj: { a?: number; b?: number } = { a: 10, b: 20 }\nobj.a! += 5\nlet p: number | null = 0\nlet q: number | null = 0\n;[p!, q!] = [7, 8]\n;({ a: p! } = { a: 9 })\ndelete o!.k\nclass Sup { v = 1 }\nclass Sub extends Sup { m() { super.v! = 5; super.v!++; return this.v } }\nreturn [a, b, c, d, x, obj.a, p, q, \"k\" in o, new Sub().m()]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        103,
        5,
        5,
        5,
        3,
        15,
        9,
        8,
        false,
        null
      ],
      "logs": []
    }
  },
  {
    "name": "generics functions arrows classes calls new tagged templates and instantiation",
    "code": "function id<T, U extends T = T>(x: T, y?: U): [T, U | undefined] { return [x, y] }\nconst f = <T,>(x: T): T => x\nconst f2 = <const T extends string>(x: T): T => x\nconst af = async <T>(x: T): Promise<T> => x\nconst fnExpr = function<T>(x: T): T { return x }\nconst g = id<number>\nconst opt: { fn?: <T>(x: T) => T } = { fn: id }\nconst map = new Map<string, Array<number>>([[\"a\", [1, 2]]])\nconst nested: Record<string, Map<string, Set<number>>> = {}\ntype Defaulted<T = Array<number>> = T\nconst defVal: Defaulted = [3]\nfunction tag<T>(s: TemplateStringsArray, v: T): [string, T] { return [s[0]!, v] }\nreturn [\n  id<number>(1, 2),\n  f<string>(\"ok\"),\n  f2(\"const\"),\n  await af<number>(4),\n  fnExpr<boolean>(true),\n  g(5),\n  opt.fn?.<number>(6),\n  map.get(\"a\"),\n  Object.keys(nested),\n  defVal,\n  tag<number>`hi ${7 as number}`,\n]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        [
          1,
          2
        ],
        "ok",
        "const",
        4,
        true,
        [
          5,
          null
        ],
        [
          6,
          null
        ],
        [
          1,
          2
        ],
        [],
        [
          3
        ],
        [
          "hi ",
          7
        ]
      ],
      "logs": []
    }
  },
  {
    "name": "generic vs comparison and ternary disambiguation",
    "code": "const a = 1, b = 2, c = 0\nconst cond = true\nconst paren = cond ? (a) : b => b\nconst typed = cond ? (x: number): number => x + 1 : y => y\nconst body = cond ? x => (a) : y => y\nreturn [a < b > c, a < b > -1, cond ? (1) : 2, (false ? 1 : 2), paren, typed(1), body(0)]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        true,
        true,
        1,
        2,
        1,
        2,
        1
      ],
      "logs": []
    }
  },
  {
    "name": "top-level await and for await",
    "code": "const seen: number[] = []\nfor await (const n of [1, 2] as number[]) seen.push(n)\nreturn [seen, await Promise.resolve(3 as number)]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        [
          1,
          2
        ],
        3
      ],
      "logs": []
    }
  },
  {
    "name": "typed arrow functions and optional and rest params",
    "code": "const f = (a: number, b?: string, c: number = 10, ...rest: boolean[]): [number, string | undefined, number, number] =>\n  [a, b, c, rest.length]\nconst g = async (x: number): Promise<number> => x * 3\nconst h = ({ a }: { a: number }, [b]: [number]): number => a + b\nreturn [f(1, undefined, undefined, true, false), await g(4), h({ a: 2 }, [3])]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        [
          1,
          null,
          10,
          2
        ],
        12,
        5
      ],
      "logs": []
    }
  },
  {
    "name": "explicit this parameter and type predicates",
    "code": "function greet(this: { name: string }, prefix: string): string {\n  return prefix + this.name\n}\nfunction isNum(x: unknown): x is number { return typeof x === \"number\" }\nfunction assertStr(x: unknown): asserts x is string {\n  if (typeof x !== \"string\") throw new Error(\"not string\")\n}\nfunction assertOk(x: unknown): asserts x {\n  if (!x) throw new Error(\"falsy\")\n}\nassertStr(\"ok\")\nassertOk(1)\nreturn [greet.length, greet.call({ name: \"world\" }, \"hi \"), isNum(1), isNum(\"a\")]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        1,
        "hi world",
        true,
        false
      ],
      "logs": []
    }
  },
  {
    "name": "function and class overloads in strict mode",
    "code": "\"use strict\"\nfunction combine(a: number, b: number): number;\nfunction combine(a: string, b: string): string;\nfunction combine(a: number | string, b: number | string): number | string {\n  return (a as any) + (b as any)\n}\nclass Pair {\n  v: number | string\n  constructor(x: number);\n  constructor(x: string);\n  constructor(x: number | string) { this.v = x }\n  fmt(prefix: string): string;\n  fmt(prefix: number): string;\n  fmt(prefix: string | number): string { return String(prefix) + \":\" + String(this.v) }\n}\nreturn [combine(1, 2), combine(\"a\", \"b\"), new Pair(7).fmt(\"n\")]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        3,
        "ab",
        "n:7"
      ],
      "logs": []
    }
  },
  {
    "name": "class modifiers abstract declare index signatures and field semantics",
    "code": "interface HasTag { readonly tag: string }\nabstract class Base<T> implements HasTag {\n  public readonly tag: string = \"base\"\n  public static count: number = 0\n  private static readonly secret: number = 99\n  declare ghost: number\n  abstract val: T\n  [key: string]: unknown\n  protected constructor(protected_v: T) {\n    Base.count++\n    this._v = protected_v\n  }\n  private _v: T\n  public abstract get(): T\n  protected read(): T { return this._v }\n  public static getSecret(): number { return Base.secret }\n}\nclass Sub extends Base<number> {\n  val: number\n  uninit: number\n  public override get(): number { return this.read() }\n  constructor(n: number) {\n    super(n)\n    this.val = n\n  }\n}\nconst s = new Sub(42)\nclass ModNames {\n  public = 1\n  private() { return 2 }\n  readonly = 3\n  declare = 4\n  override = 5\n  abstract = 6\n  static public = 7\n}\nconst mn = new ModNames()\nreturn [\n  s.tag, s.get(), s.val, \"uninit\" in s, s.uninit === undefined, \"ghost\" in s, Base.count, Base.getSecret(),\n  mn.public, mn.private(), mn.readonly, mn.declare, mn.override, mn.abstract, ModNames.public,\n]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        "base",
        42,
        42,
        true,
        true,
        false,
        1,
        99,
        1,
        2,
        3,
        4,
        5,
        6,
        7
      ],
      "logs": []
    }
  },
  {
    "name": "object literal typed and generic methods and accessors",
    "code": "const obj = {\n  _v: 1 as number,\n  m<T>(this: { _v: number }, x: T): [number, T] { return [this._v, x] },\n  get v(): number { return this._v },\n  set v(n: number) { this._v = n },\n}\nobj.v = 7\nreturn [obj.m<string>(\"hi\"), obj.v]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        [
          7,
          "hi"
        ],
        7
      ],
      "logs": []
    }
  },
  {
    "name": "import type and export type erasure",
    "code": "import type { Foo } from \"missing-a\"\nimport type Def from \"missing-b\"\nimport type * as NS from \"missing-c\"\nimport { type Bar } from \"missing-d\"\nimport Def2, { type Baz, a } from \"mod\"\nexport type { Foo, Def, NS, Bar, Baz }\nexport type * from \"missing-e\"\nexport type * as Re from \"missing-f\"\nexport interface ExportedI { x: number }\nexport type ExportedT = string\nexport declare const exportedDecl: number\nexport function exportedOverload(x: number): number;\nexport namespace ExportedNs { export type Inner = number }\nexport { type ExportedI }\nexport as namespace GlobalLib\nreturn [Def2.b, a]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        20,
        10
      ],
      "logs": []
    }
  },
  {
    "name": "declare ambient does not shadow host globals",
    "code": "declare const double: (n: number) => number\ndeclare let x: string\ndeclare var y: number\ndeclare function noop(): void\ndeclare class Ghost { constructor(a: number) }\ndeclare abstract class AbsGhost {}\ndeclare enum AmbientE { A, B }\ndeclare const enum AmbientCE { C }\ndeclare namespace AmbientNS { const k: number }\ndeclare module \"ambient-mod\" { export const m: number }\ndeclare global { interface Window { custom: number } }\nreturn double(21)",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": 42,
      "logs": []
    }
  },
  {
    "name": "type-only namespaces erased",
    "code": "namespace Empty {}\nnamespace TypesOnly {\n  export type T = number\n  export interface I { x: T }\n  namespace Inner {\n    type U = string\n  }\n}\nnamespace A.B {\n  export type C = boolean\n}\nconst x: TypesOnly.T = 9\nconst y: A.B.C = true\nreturn [x, y]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        9,
        true
      ],
      "logs": []
    }
  },
  {
    "name": "catch annotation and repl trailing type declarations",
    "code": "let msg: string = \"\"\ntry {\n  throw new Error(\"boom\")\n} catch (e: unknown) {\n  msg = (e as Error).message\n}\nmsg\ntype Trailing = number\ninterface AlsoTrailing {}",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": "boom",
      "logs": []
    }
  },
  {
    "name": "type-only program returns null",
    "code": "type A = number\ninterface B { x: A }",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": null,
      "logs": []
    }
  },
  {
    "name": "contextual keywords as identifiers and newline rules",
    "code": "const type = 1\nconst declare = 2\nconst abstract = 3\nconst namespace = 4\nconst module = 5\nconst as = 6\nconst satisfies = 7\nconst afterBang = 1\n!false\nconst afterAs = 1\nas\nconst afterSat = 1\nsatisfies\nreturn [type, declare, abstract, namespace, module, as, satisfies]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        1,
        2,
        3,
        4,
        5,
        6,
        7
      ],
      "logs": []
    }
  },
  {
    "name": "Function.prototype.toString on TypeScript functions and methods",
    "code": "function f(x: number): number { return x }\nconst id = <T>(x: T): T => x\nabstract class A {\n  public m(x: number): number { return x }\n  public static sm(x: number): number { return x }\n  protected static override async *gen<T>(x: T): AsyncGenerator<T> { yield x }\n}\nreturn [f.toString(), id.toString(), A.toString(), A.prototype.m.toString(), A.sm.toString(), A.gen.toString()]",
    "typescript": true,
    "compile": {
      "ok": true
    },
    "execute": {
      "ok": true,
      "value": [
        "function f(x: number): number { return x }",
        "<T>(x: T): T => x",
        "abstract class A {\n  public m(x: number): number { return x }\n  public static sm(x: number): number { return x }\n  protected static override async *gen<T>(x: T): AsyncGenerator<T> { yield x }\n}",
        "m(x: number): number { return x }",
        "sm(x: number): number { return x }",
        "async *gen<T>(x: T): AsyncGenerator<T> { yield x }"
      ],
      "logs": []
    }
  },
  {
    "name": "refuse enum",
    "code": "const a = 1\nenum Color { Red, Green }",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse const enum in unreached block",
    "code": "if (false) { const enum Dir { Up, Down } }",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:14",
        "location": [
          1,
          14
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:14",
        "location": [
          1,
          14
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse export enum",
    "code": "export enum E { A }",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:8",
        "location": [
          1,
          8
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript enums are not supported. Use a plain object instead.\n    at <program>:1:8",
        "location": [
          1,
          8
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse namespace with values",
    "code": "const a = 1\nnamespace N { export const x = 1 }",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse nested namespace with values",
    "code": "namespace Outer {\n  type T = number\n  namespace Inner { export const x = 1 }\n}",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:1:1",
        "location": [
          1,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript namespaces with runtime values are not supported.\n    at <program>:1:1",
        "location": [
          1,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse constructor param property",
    "code": "class A {\n  constructor(x: number, private readonly y: string = \"a\") {}\n}",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript parameter properties are not supported. Declare and assign the field in the constructor instead.\n    at <program>:2:26",
        "location": [
          2,
          26
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript parameter properties are not supported. Declare and assign the field in the constructor instead.\n    at <program>:2:26",
        "location": [
          2,
          26
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse class decorator",
    "code": "const a = 1\n@dec\nclass A {}",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse member decorator",
    "code": "class A {\n  @dec\n  m() {}\n}",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:2:3",
        "location": [
          2,
          3
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:2:3",
        "location": [
          2,
          3
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse param decorator",
    "code": "class A {\n  m(@dec x: number) {}\n}",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:2:5",
        "location": [
          2,
          5
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:2:5",
        "location": [
          2,
          5
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse import equals",
    "code": "const a = 1\nimport fs = require(\"fs\")",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse import type equals",
    "code": "import type fs = require(\"fs\")",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:1:1",
        "location": [
          1,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript 'import =' declarations are not supported.\n    at <program>:1:1",
        "location": [
          1,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse export equals",
    "code": "const x = 1\nexport = x",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript 'export =' declarations are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: TypeScript 'export =' declarations are not supported.\n    at <program>:2:1",
        "location": [
          2,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "refuse angle bracket assertion",
    "code": "const x = 1\nconst y = <number>x",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Angle-bracket type assertions are not supported. Use 'as' instead.\n    at <program>:2:11",
        "location": [
          2,
          11
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "UnsupportedSyntax",
        "message": "SyntaxError: Angle-bracket type assertions are not supported. Use 'as' instead.\n    at <program>:2:11",
        "location": [
          2,
          11
        ]
      },
      "logs": []
    }
  },
  {
    "name": "js mode refuses type annotation",
    "code": "const x: number = 1",
    "typescript": false,
    "compile": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Unexpected token ':'. Code must be plain JavaScript written as a program body.\n    at <program>:1:8\n\n> 1 | const x: number = 1\n    |        ^",
        "location": [
          1,
          8
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Unexpected token ':'. Code must be plain JavaScript written as a program body.\n    at <program>:1:8\n\n> 1 | const x: number = 1\n    |        ^",
        "location": [
          1,
          8
        ]
      },
      "logs": []
    }
  },
  {
    "name": "js mode refuses decorator as ParseError",
    "code": "@dec class A {}",
    "typescript": false,
    "compile": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:1:1\n\n> 1 | @dec class A {}\n    | ^",
        "location": [
          1,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Decorators are not supported.\n    at <program>:1:1\n\n> 1 | @dec class A {}\n    | ^",
        "location": [
          1,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "ts mode still refuses value export as ParseError",
    "code": "export const x: number = 1",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:1:1\n\n> 1 | export const x: number = 1\n    | ^",
        "location": [
          1,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:1:1\n\n> 1 | export const x: number = 1\n    | ^",
        "location": [
          1,
          1
        ]
      },
      "logs": []
    }
  },
  {
    "name": "ts mode refuses an export list as it does in js mode",
    "code": "const x = 1\nexport { x }",
    "typescript": true,
    "compile": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:2:1\n\n  1 | const x = 1\n> 2 | export { x }\n    | ^",
        "location": [
          2,
          1
        ]
      }
    },
    "execute": {
      "ok": false,
      "error": {
        "kind": "ParseError",
        "message": "SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:2:1\n\n  1 | const x = 1\n> 2 | export { x }\n    | ^",
        "location": [
          2,
          1
        ]
      },
      "logs": []
    }
  }
]

const recorded = (error: Diagnostic) => ({
  kind: error.kind,
  message: error.message,
  ...(error.location ? { location: [error.location.line, error.location.column] } : {}),
})

const makeMemoryStore = () => {
  const blobs = new Map<string, Uint8Array>()
  let next = 0
  return {
    blobs,
    store: {
      put: (bytes: Uint8Array) => {
        const key = `k${++next}`
        blobs.set(key, bytes)
        return key
      },
      get: (key: string) => {
        const bytes = blobs.get(key)
        if (!bytes) throw new Error(`missing key ${key}`)
        return bytes
      },
    },
  }
}

describe("erasable TypeScript", () => {
  const makeRuntime = (options?: Runtime.Options) =>
    Runtime.make({
      ...options,
      globals: () => ({
        double: Host.fn(([n]) => Number(n) * 2),
        mod: { a: 10, b: 20 },
      }),
    })

  test("matches all 36 parity cases: erasure, refusals with locations, and JavaScript mode", async () => {
    expect(PARITY_CASES.length).toBe(36)
    for (const entry of PARITY_CASES) {
      const rt = makeRuntime()
      const options = { typescript: entry.typescript }
      const compiled = rt.compile(entry.code, options)
      expect<unknown>(compiled.ok ? { ok: true } : { ok: false, error: recorded(compiled.error) }, entry.name).toEqual(
        entry.compile,
      )
      if (compiled.ok) expect(compiled.value.typescript, entry.name).toBe(entry.typescript)

      const executed = await rt.execute(entry.code, options)
      expect<unknown>(
        executed.ok
          ? { ok: true, value: executed.value, logs: executed.logs ?? [] }
          : { ok: false, error: recorded(executed.error), logs: executed.logs ?? [] },
        entry.name,
      ).toEqual(entry.execute)

      if (compiled.ok) {
        const fromCompiled = await rt.execute(compiled.value)
        expect(fromCompiled, `${entry.name} (precompiled)`).toEqual(executed)
      }
    }
  })

  test("compiler edge cases: ambient global enum, template in ambient, declare const, TDZ, constant folding, imports, trailing types", async () => {
    const rt = makeRuntime()

    // Ambient enum and template literal type inside `declare global` are erased.
    const declGlobal = await rt.execute(
      "declare global { enum E { A } type Tag = `x_${string}` }\nreturn 5",
      { typescript: true },
    )
    expect(declGlobal).toEqual({ ok: true, value: 5, metadata: null })
    const declGlobalCompiled = rt.compile("declare global { enum E { A } }\nreturn 5", { typescript: true })
    expect(declGlobalCompiled.ok && declGlobalCompiled.value.typescript).toBe(true)

    // `declare const` does not shadow host globals or bind variables.
    const declConst = await rt.execute(
      "declare const x = 1\ndeclare const double = 99\nreturn [typeof x, double(21)]",
      { typescript: true },
    )
    expect(declConst).toEqual({ ok: true, value: ["undefined", 42], metadata: null })

    // Declaration merging with `interface` preserves `const` TDZ.
    const tdzInterface = await rt.execute("interface x {}\nconst x = x\nreturn x", { typescript: true })
    expect(tdzInterface.ok).toBe(false)
    if (!tdzInterface.ok) {
      expect(tdzInterface.error.kind).toBe("ExecutionFailure")
      expect(tdzInterface.error.message).toContain("ReferenceError")
      expect(tdzInterface.error.message).toContain("before initialization")
    }

    // Hoisted overloaded function still respects `const` TDZ.
    const tdzOverload = await rt.execute(
      "function read(): number;\nfunction read(): number { return value }\nconst early = read()\nconst value = 7\nreturn early",
      { typescript: true },
    )
    expect(tdzOverload.ok).toBe(false)
    if (!tdzOverload.ok) {
      expect(tdzOverload.error.kind).toBe("ExecutionFailure")
      expect(tdzOverload.error.message).toContain("ReferenceError")
      expect(tdzOverload.error.message).toContain("before initialization")
    }
    const okOverload = await rt.execute(
      "function read(): number;\nfunction read(): number { return value }\nconst value = 7\nreturn read()",
      { typescript: true },
    )
    expect(okOverload).toEqual({ ok: true, value: 7, metadata: null })

    // Constant folding through `as`, `satisfies`, `!`.
    const folded = await rt.execute(
      "const N: number = 10 as number\nconst M = (5 as number)!\nreturn N + (5 satisfies number) + M - 5",
      { typescript: true },
    )
    expect(folded).toEqual({ ok: true, value: 15, metadata: null })

    // Named import with only `type` specifiers is erased without touching the module.
    const typeOnlyImport = await rt.execute('import { type Foo } from "does-not-exist"\nreturn 7', { typescript: true })
    expect(typeOnlyImport).toEqual({ ok: true, value: 7, metadata: null })

    // Trailing type declarations do not swallow the final expression's implicit return.
    const trailingTypes = await rt.execute(
      "const value: number = 5\nvalue\ntype Trailing = number\ninterface AlsoTrailing {}",
      { typescript: true },
    )
    expect(trailingTypes).toEqual({ ok: true, value: 5, metadata: null })
  })

  test("wrapped callee names, NamedEvaluation through as, super.m!(), delete o?.k!, and refusal edge cases", async () => {
    const rt = Runtime.make()

    const callErr = await rt.execute("const o = { m: 1 };\n(o.m as any)()", { typescript: true })
    expect(callErr.ok).toBe(false)
    if (!callErr.ok) expect(callErr.error.message).toContain("o.m")

    const newErr = await rt.execute("const X = 1\nnew (X as any)()", { typescript: true })
    expect(newErr.ok).toBe(false)
    if (!newErr.ok) expect(newErr.error.message).toContain("X")

    const edge = await rt.execute(
      `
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
      `,
      { typescript: true },
    )
    expect(edge).toEqual({ ok: true, value: [12, true, false, "undefined", "fn1", "Cls1"], metadata: null })

    // Directive inside namespace is rejected as non-type-only; mixed/default value exports remain ParseError.
    const nsDirective = rt.compile('namespace N { "use strict" }', { typescript: true })
    expect(nsDirective.ok).toBe(false)
    if (!nsDirective.ok) expect(nsDirective.error.kind).toBe("UnsupportedSyntax")

    const mixedExport = rt.compile("const b = 1\nexport { type A, b }", { typescript: true })
    expect(mixedExport.ok).toBe(false)
    if (!mixedExport.ok) expect(mixedExport.error.kind).toBe("ParseError")

    const defaultExport = rt.compile("export default 1", { typescript: true })
    expect(defaultExport.ok).toBe(false)
    if (!defaultExport.ok) expect(defaultExport.error.kind).toBe("ParseError")
  })

  test("Runtime.make({ typescript: true }) defaults, per-call overrides, Script metadata, parseProgram, and cache separation", async () => {
    const tsCode = "declare const double: (n: number) => number\nconst x: number = 21\nreturn double(x)"
    const plainCode = "const n = 1; return n + 2"

    // Default runtime rejects TS syntax.
    const jsRt = makeRuntime()
    expect(jsRt.compile(tsCode).ok).toBe(false)
    expect((await jsRt.execute(tsCode)).ok).toBe(false)

    // Runtime with typescript: true enables TS by default and allows per-call override to false.
    const tsRt = makeRuntime({ typescript: true })
    const compiledTs = tsRt.compile(tsCode)
    expect(compiledTs.ok).toBe(true)
    if (!compiledTs.ok) return
    expect(compiledTs.value.typescript).toBe(true)
    expect(compiledTs.value.globals).toEqual(["double"])
    const parsedTs = parseProgram(tsCode, { typescript: true })
    expect(parsedTs.ok).toBe(true)
    if (parsedTs.ok) {
      expect(parsedTs.source.typescript).toBe(true)
      expect(compiledTs.value.ast).toEqual(parsedTs.program)
    }

    expect(parseProgram(tsCode).ok).toBe(false)
    expect(tsRt.compile(tsCode, { typescript: false }).ok).toBe(false)
    expect((await tsRt.execute(tsCode)).ok).toBe(true)
    expect(await tsRt.execute(tsCode)).toEqual({ ok: true, value: 42, metadata: null })
    expect((await tsRt.execute(tsCode, { typescript: false })).ok).toBe(false)
    expect(await tsRt.program(tsCode).run()).toEqual({ ok: true, value: 42, metadata: null })
    expect((await tsRt.program(tsCode, { typescript: false }).run()).ok).toBe(false)

    // Precompiled Script runs as compiled regardless of the runtime's default.
    expect(await jsRt.execute(compiledTs.value)).toEqual({ ok: true, value: 42, metadata: null })
    expect(await jsRt.program(compiledTs.value).run()).toEqual({ ok: true, value: 42, metadata: null })

    // Compile cache separates JS and TS entries for the exact same source string.
    const aJs = jsRt.compile(plainCode)
    const aJs2 = tsRt.compile(plainCode, { typescript: false })
    const aTs = tsRt.compile(plainCode)
    const aTs2 = jsRt.compile(plainCode, { typescript: true })
    expect(aJs.ok && aJs2.ok && aTs.ok && aTs2.ok).toBe(true)
    if (!aJs.ok || !aJs2.ok || !aTs.ok || !aTs2.ok) return
    expect(aJs.value.typescript).toBe(false)
    expect(aTs.value.typescript).toBe(true)
    expect(aJs.value).toBe(aJs2.value)
    expect(aTs.value).toBe(aTs2.value)
    expect(aJs.value).not.toBe(aTs.value)
  })

  test("Effect API supports typescript defaults and per-call overrides across compile, execute, program, and sessions", async () => {
    const rt = EffectRuntime.make({
      typescript: true,
      globals: () => ({
        double: EffectHost.fn(([n]) => Effect.succeed(Number(n) * 2)),
      }),
    })
    const code = "declare const double: (n: number) => number; const x: number = 21; return double(x)"
    const compiled = rt.compile(code)
    expect(compiled.ok && compiled.value.typescript).toBe(true)
    expect(rt.compile(code, { typescript: false }).ok).toBe(false)

    expect(await Effect.runPromise(rt.execute(code))).toEqual({ ok: true, value: 42, metadata: null })
    expect((await Effect.runPromise(rt.execute(code, { typescript: false }))).ok).toBe(false)
    expect(await Effect.runPromise(rt.program(code).run())).toEqual({ ok: true, value: 42, metadata: null })

    const session = rt.experimental.session()
    expect(await Effect.runPromise(session.eval("let n: number = 10; const inc = (d: number): number => (n += d)"))).toEqual({
      ok: true,
      value: null,
      metadata: null,
    })
    expect((await Effect.runPromise(session.eval("const bad: number = 1", { typescript: false }))).ok).toBe(false)
    expect(await Effect.runPromise(session.eval("inc(5)"))).toEqual({ ok: true, value: 15, metadata: null })

    const saved = await Effect.runPromise(session.save())
    const plainEffectRt = EffectRuntime.make()
    const restored = await Effect.runPromise(plainEffectRt.experimental.restore(toBytes(saved)))
    expect(await Effect.runPromise(restored.eval("inc(7)"))).toEqual({ ok: true, value: 22, metadata: null })
    expect((await Effect.runPromise(restored.eval("const y: number = 1"))).ok).toBe(false)
    expect(await Effect.runPromise(restored.eval("const y: number = 1; y", { typescript: true }))).toEqual({
      ok: true,
      value: 1,
      metadata: null,
    })
  })

  test("suspends and resumes a TypeScript program through bytes, omits flag on JS snapshots, and rejects invalid flags", async () => {
    const tsCode = `
      declare const fetchNum: (n: number) => Promise<number>
      interface Acc { total: number }
      const acc: Acc = { total: 0 }
      for (const n of [1, 2, 3] as readonly number[]) {
        acc.total += await fetchNum(n)
      }
      return acc.total
    `
    const suspendCode = async (code: string, options?: Runtime.ProgramOptions) => {
      const reached = Promise.withResolvers<void>()
      const waiting = Runtime.make({
        globals: () => ({
          fetchNum: Host.fn(
            ([n]) => {
              if (n === 2) {
                reached.resolve()
                return new Promise(() => {})
              }
              return Number(n) * 10
            },
            { type: "async", idempotent: true },
          ),
        }),
      })
      const program = waiting.program(code, options)
      const running = program.run()
      await reached.promise
      const suspended = await program.suspend()
      await running
      expect(suspended.ok).toBe("suspended")
      if (suspended.ok !== "suspended") throw new Error("expected suspend")
      return suspended.state
    }

    const resuming = Runtime.make({
      globals: () => ({
        fetchNum: Host.fn(([n]) => Number(n) * 10, { type: "async", idempotent: true }),
      }),
    })

    // TypeScript snapshot records `typescript: true` and resumes on a plain JS runtime.
    const tsState = await suspendCode(tsCode, { typescript: true })
    expect(tsState.header.sources[0]?.typescript).toBe(true)
    const decodedTs = fromBytes(toBytes(tsState))
    const finishedTs = await resuming.resume(decodedTs as never).run()
    expect(finishedTs).toEqual({ ok: true, value: 60, metadata: null })

    // Plain JS snapshot omits `typescript` completely from header.sources.
    const jsState = await suspendCode("return await fetchNum(2)")
    expect("typescript" in jsState.header.sources[0]!).toBe(false)
    const finishedJs = await resuming.resume(toBytes(jsState)).run()
    expect(finishedJs).toEqual({ ok: true, value: 20, metadata: null })

    // Invalid non-boolean `typescript` flags in snapshot headers are rejected with SnapshotError.
    for (const bad of [1, "yes", null, {}]) {
      const tampered = {
        ...tsState,
        header: {
          ...tsState.header,
          sources: [{ ...tsState.header.sources[0]!, typescript: bad }],
        },
      }
      await expect(resuming.resume(tampered as never).run()).rejects.toThrow(SnapshotError)
    }
  })

  test("persistent sessions: defaults, overrides, mixed JS & TS cells, cross-cell types, save/restore, suspend/resume, and unload/reload", async () => {
    const tsRt = Runtime.make({ typescript: true })
    const jsRt = Runtime.make()

    // Session inherits runtime default and allows overriding to false.
    const jsSessionOnTsRt = tsRt.experimental.session({ typescript: false })
    expect((await jsSessionOnTsRt.eval("const x: number = 1")).ok).toBe(false)
    expect(await jsSessionOnTsRt.eval("const x: number = 1; x", { typescript: true })).toEqual({
      ok: true,
      value: 1,
      metadata: null,
    })

    // Mixed JS and TS cells in one session, plus cross-cell redeclarations with types.
    const { store, blobs } = makeMemoryStore()
    const session = jsRt.experimental.session({ typescript: true, store })
    expect(
      await session.eval(
        `
        interface Counter { step: (n: number) => number }
        let total: number = 10
        const tsAdder = (delta: number): number => {
          total += delta
          return total
        }
        `,
      ),
    ).toEqual({ ok: true, value: null, metadata: null })

    // Per-cell override to JS can still call the TS closure and read/write its binding.
    expect(await session.eval("const jsAdder = (d) => tsAdder(d); jsAdder(5)", { typescript: false })).toEqual({
      ok: true,
      value: 15,
      metadata: null,
    })
    // Cross-cell redeclaration with types works (var/function hoisting + let/const shadowing).
    expect(await session.eval("var shared: number = 1; function fn(x: number): number { return x + shared }")).toEqual({
      ok: true,
      value: null,
      metadata: null,
    })
    expect(await session.eval("var shared: number = 2; fn(10)")).toEqual({ ok: true, value: 12, metadata: null })

    // Save idle session: verify TS cell sources carry `typescript: true` and JS cell sources omit it.
    const saved = session.save()
    const tsSources = saved.header.sources.filter((s) => s.typescript === true)
    const jsSources = saved.header.sources.filter((s) => !("typescript" in s))
    expect(tsSources.length).toBeGreaterThanOrEqual(1)
    expect(jsSources.length).toBeGreaterThanOrEqual(1)

    // Restore on a plain JS runtime: saved TS cells re-parse as TS, new cells default to JS (`setup.typescript`).
    const restoredOnJs = jsRt.experimental.restore(toBytes(saved), { store })
    expect(await restoredOnJs.eval("jsAdder(3)")).toEqual({ ok: true, value: 18, metadata: null })
    expect((await restoredOnJs.eval("const typed: number = 1")).ok).toBe(false)
    expect(await restoredOnJs.eval("const typed: number = 1; typed", { typescript: true })).toEqual({
      ok: true,
      value: 1,
      metadata: null,
    })

    // Restore on a TS runtime: new cells default to TS.
    const restoredOnTs = tsRt.experimental.restore(toBytes(saved), { store })
    expect(await restoredOnTs.eval("const typed: number = tsAdder(2); typed")).toEqual({
      ok: true,
      value: 17,
      metadata: null,
    })

    // Plain JS-only session omits `typescript` from all saved sources.
    const plainSession = jsRt.experimental.session()
    await plainSession.eval("const f = (x) => x + 1")
    const plainSaved = plainSession.save()
    for (const s of plainSaved.header.sources) {
      expect("typescript" in s).toBe(false)
    }

    // Tampered non-boolean `typescript` on a session snapshot source is rejected.
    const badSessionSnap = {
      ...saved,
      header: {
        ...saved.header,
        sources: saved.header.sources.map((s, i) => (i === 0 ? { ...s, typescript: "true" } : s)),
      },
    }
    expect(() => jsRt.experimental.restore(badSessionSnap as never, { store })).toThrow(SnapshotError)

    // Unload a TS closure (dropping its source AST/bytecode from memory) and lazily reload it from store.
    const unloadSession = jsRt.experimental.session({ typescript: true, store })
    expect(
      await unloadSession.eval(
        "let acc: number = 100; const bump = (n: number): number => { acc += n; return acc }",
      ),
    ).toEqual({ ok: true, value: null, metadata: null })
    const unloaded = await unloadSession.unload(["bump", "acc"])
    expect([...unloaded.unloaded].sort()).toEqual(["acc", "bump"])
    expect(unloaded.keys.length).toBeGreaterThan(0)

    // Verify the closure's island blob records `typescript: true` on the TS source.
    const findIslandWithSources = (keys: ReadonlyArray<string>) =>
      keys
        .map((key) => ({
          key,
          json: JSON.parse(new TextDecoder().decode(blobs.get(key)!)) as {
            sources: Array<Record<string, unknown>>
          },
        }))
        .find((entry) => entry.json.sources.length > 0)!
    const tsIsland = findIslandWithSources(unloaded.keys)
    expect(tsIsland).toBeDefined()
    expect(tsIsland.json.sources.every((s) => s.typescript === true)).toBe(true)

    // Calling the unloaded TS closure faults the island back in and re-parses the TS source cleanly.
    expect(await unloadSession.eval("bump(23)")).toEqual({ ok: true, value: 123, metadata: null })

    // A plain JS closure unloaded to the same store omits `typescript` from its island blob.
    expect(await unloadSession.eval("const jsInc = (n) => n + 1", { typescript: false })).toEqual({
      ok: true,
      value: null,
      metadata: null,
    })
    const unloadedJs = await unloadSession.unload(["jsInc"])
    const jsIsland = findIslandWithSources(unloadedJs.keys)
    expect(jsIsland.json.sources.every((s) => !("typescript" in s))).toBe(true)

    // Re-unload, save session, restore in a fresh plain JS runtime, and fault in the TS closure there.
    const unloadedAgain = await unloadSession.unload(["bump", "acc"])
    expect([...unloadedAgain.unloaded].sort()).toEqual(["acc", "bump"])
    const restoredWithStore = jsRt.experimental.restore(toBytes(unloadSession.save()), { store })
    expect(await restoredWithStore.eval("bump(7)")).toEqual({ ok: true, value: 130, metadata: null })

    // Tampered island blob with non-boolean `typescript` fails with SnapshotError on fault.
    const badIsland = findIslandWithSources(unloadedAgain.keys)
    badIsland.json.sources[0]!.typescript = 123
    const badStore = {
      put: store.put,
      get: (key: string) =>
        key === badIsland.key ? new TextEncoder().encode(JSON.stringify(badIsland.json)) : store.get(key),
    }
    const restoredBad = jsRt.experimental.restore(toBytes(unloadSession.save()), { store: badStore })
    await expect(restoredBad.eval("bump(1)")).rejects.toThrow(SnapshotError)
  })

  test("persistent session mid-cell suspend and resume for a TypeScript cell", async () => {
    const reached = Promise.withResolvers<void>()
    const waitingRt = Runtime.make({
      globals: () => ({
        step: Host.fn(
          ([n]) => {
            if (n === 2) {
              reached.resolve()
              return new Promise(() => {})
            }
            return Number(n) * 10
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const session = waitingRt.experimental.session({ typescript: true })
    await session.eval("let runningTotal: number = 0")

    const cellProg = session.program(
      `
      declare const step: (n: number) => Promise<number>
      for (const n of [1, 2, 3] as readonly number[]) {
        runningTotal += await step(n)
      }
      return runningTotal
      `,
    )
    const runPromise = cellProg.run()
    await reached.promise
    const suspended = await cellProg.suspend()
    await runPromise
    expect(suspended.ok).toBe("suspended")
    if (suspended.ok !== "suspended") return
    expect(suspended.state.header.sources.some((s) => s.typescript === true)).toBe(true)

    // Resume on a plain JS runtime: the in-flight TS cell finishes cleanly, and later cells default to JS.
    const resumingRt = Runtime.make({
      globals: () => ({
        step: Host.fn(([n]) => Number(n) * 10, { type: "async", idempotent: true }),
      }),
    })
    const resumed = resumingRt.experimental.resume(toBytes(suspended.state))
    expect(await resumed.program.run()).toEqual({ ok: true, value: 60, metadata: null })
    expect(await resumed.session.eval("runningTotal")).toEqual({ ok: true, value: 60, metadata: null })
    expect((await resumed.session.eval("const x: number = 1")).ok).toBe(false)
    expect(await resumed.session.eval("const x: number = 1; runningTotal + x", { typescript: true })).toEqual({
      ok: true,
      value: 61,
      metadata: null,
    })
  })
})

describe("erasable TypeScript review fixes", () => {
  const rt = Runtime.make({ globals: () => ({ mod: { a: 1, type: 2 } }) })
  const run = (code: string) => rt.execute(code, { typescript: true })
  const value = async (code: string) => {
    const result = await run(code)
    if (!result.ok) throw new Error(`${code}: ${result.error.message}`)
    return result.value
  }
  const kind = async (code: string) => {
    const result = await run(code)
    return result.ok ? "ok" : result.error.kind
  }
  const timed = (code: string) => {
    const start = performance.now()
    const parsed = parseProgram(code, { typescript: true })
    return { ok: parsed.ok, ms: performance.now() - start }
  }

  test("nested arrow, async arrow, and function type candidates parse in linear time", async () => {
    const depth = 25
    const repros = [
      "async(x = ".repeat(depth) + "1" + ")".repeat(depth),
      "(x = ".repeat(depth) + "1" + ", a ? b : c)".repeat(depth),
      "type X = " + "((a: ".repeat(depth) + "number" + ") => void)".repeat(depth),
    ]
    for (const code of repros) {
      const parsed = timed(code)
      expect(parsed.ok).toBe(true)
      expect(parsed.ms).toBeLessThan(1000)
    }

    const shapes = (n: number) => [
      // Valid nested typed arrows and async arrows.
      "const f = " + "(x = ".repeat(n) + "1" + "): number => 1".repeat(n),
      "const f = " + "async (x = ".repeat(n) + "1" + "): Promise<number> => 1".repeat(n),
      "const f = " + "(x: number = ".repeat(n) + "1" + ") => 1".repeat(n),
      // Non-arrows with ternaries and parenthesized consequents and alternates.
      "const a = 1, b = 2, c = 3\n" + "(x = a ? b : (".repeat(n) + "1" + "), a ? b : c)".repeat(n),
      "const c = false\n" + "c ? (x = ".repeat(n) + "1" + ") : 2".repeat(n),
      "const c = false\n" + "c ? (x = ".repeat(n) + "1" + "): number => 2 : 3".repeat(n),
      "const c = false\n" + "(x = c ? (".repeat(n) + "1" + ") : (b) => 1)".repeat(n),
      // Regular expressions, non-null assertions, and template literals inside the parentheses.
      "(x = /a/, y = ".repeat(n) + "1" + ", a ? b : c)".repeat(n),
      "(x = a! / 1, y = ".repeat(n) + "1" + ", a ? b : c)".repeat(n),
      "(x = `${1}`, y = ".repeat(n) + "1" + ", a ? b : c)".repeat(n),
      // Class methods whose parameter defaults hold classes with methods (and overload signatures).
      "class A { m(x = class { m(x = ".repeat(n) + "1" + ") {} }) {} }".repeat(n),
      "class A { m(): void; m(x = class { m(): void; m(x = ".repeat(n) + "1" + ") {} }) {} }".repeat(n),
      // Function, parenthesized, and array types.
      "type X = " + "(".repeat(n) + "number" + ")".repeat(n),
      "type X = " + "((a: ".repeat(n) + "number" + ") => void)[]".repeat(n),
      "type X = " + "(a: number) => ".repeat(n) + "void",
      "type X = " + "((a: number) => ".repeat(n) + "void" + ")".repeat(n),
    ]
    for (const code of shapes(30)) {
      const parsed = timed(code)
      expect(parsed.ok, code).toBe(true)
      expect(parsed.ms, code).toBeLessThan(1000)
    }
    // Doubling the depth keeps the time far below the exponential blow-up.
    for (const code of shapes(400)) {
      const parsed = timed(code)
      expect(parsed.ok, code).toBe(true)
      expect(parsed.ms, code).toBeLessThan(1500)
    }

    expect(await value("const f = (x = (y = 1): number => y + 1): number => x(); f()")).toBe(2)
    expect(await value("const f = async (x = async (y: number) => y): Promise<number> => x(5); await f()")).toBe(5)
    expect(await value("type X = ((a: number) => (b: string) => void)[]\nconst t: X = []\nt.length")).toBe(0)
  })

  test("a slash after a non-null assertion or a type is division", async () => {
    expect(await value("const a = 10; const b = a! / 2; b")).toBe(5)
    expect(await value("const a = 10; const b = 2; a! / b / 5")).toBe(1)
    expect(await value("const x = 10 as Box<number> / 2; x")).toBe(5)
    expect(await value("const x = 10 as Box<number> / 2; const y = 20 / 4; [x, y]")).toEqual([5, 5])
    expect(await value("const x = 10 satisfies Box<number> / 2; const y = 20 / 4; [x, y]")).toEqual([5, 5])
    expect(await value("const x = 10 as void / 2; x")).toBe(5)
    expect(await value("const a = 4; (a! / 2)")).toBe(2)
    expect(await value("const a = 4; const f = (x = a! / 2, y: number = 1) => x + y; f()")).toBe(3)
    expect(await value("const f = (x = 10 as Box<number> / 2): number => x; f()")).toBe(5)
    expect(await value('const s = "abc"; const f = (x = !/b/.test(s)): boolean => x; f()')).toBe(false)
    expect(await value('type T = Array<number>\n/abc/.test("abc")')).toBe(true)
    expect(await kind('const x = 1 as Array<number>\n/abc/.test("abc")')).toBe("ParseError")
  })

  test("import and export declarations only appear at the top level", async () => {
    for (const code of [
      'if (true) import type { A } from "m"',
      'while (false) import type { A } from "m"',
      'lbl: import type { A } from "m"',
      "if (true) export interface A {}",
      "if (true) export type T = number",
      "if (true) export type { A }",
      "if (true) export declare const x: number",
      "if (true) export namespace N { type A = number }",
      "if (true) export as namespace Foo",
      "if (true) export function f(): void;",
      "{ export interface I {} }",
      'function f() { import type { A } from "m"; return 1 }',
    ]) {
      expect(await kind(`${code}\n1`), code).toBe("ParseError")
    }
    expect(await value('import type { A } from "m"\nexport interface I {}\n1')).toBe(1)
    expect(await value('if (false) import("m")\n1')).toBe(1)
  })

  test("template literals inside arrow parameters", async () => {
    expect(await value("const f = (x = `a${1}`): number => 1; f()")).toBe(1)
    expect(await value("const f = (a = `${1}`, b: number) => a + b; f(undefined, 2)")).toBe("12")
    expect(await value("const f = (a = `${{ x: 1 }.x}`, b: number): string => a + b; f(undefined, 2)")).toBe("12")
  })

  test("optional instantiation requires a call", async () => {
    expect(await kind("const a = { b: 1 }; a?.<number>")).toBe("ParseError")
    expect(await kind("const a = null; a?.<number>.b")).toBe("ParseError")
    expect(await value("const fn = (x: number) => x; fn?.<number>(1)")).toBe(1)
    expect(await value("const fn = null; fn?.<number>(1)")).toBe(null)
  })

  test("a comparison with a negated right operand is not an instantiation", async () => {
    expect(await value("let a = 1, b = 2, c = true; a < b > !c")).toBe(true)
  })

  test("type parameters named out, empty lists, and type operator names", async () => {
    expect(await value("type T<out extends string> = out; 1")).toBe(1)
    expect(await value("interface I<out extends number> { x: out }; 1")).toBe(1)
    expect(await value("type T<in out X, const Y extends string, out> = X; 1")).toBe(1)
    for (const code of ["function f<>() {}", "const f = <>() => 1", "class C<> {}", "interface I<> {}", "type T<> = 1"]) {
      expect(await kind(code), code).toBe("ParseError")
    }
    expect(await value("type unique = number; const x = 1 as unique\nconst y = 2; y")).toBe(2)
    expect(await value("declare const s: unique symbol; type U = unique symbol; 1")).toBe(1)
    expect(await value("type keyof = number; type X<T> = keyof extends T ? 1 : 2; const v = 3 as keyof; v")).toBe(3)
    expect(await value("type readonly = number; const v = 4 as readonly; v")).toBe(4)
    expect(await value("type K = keyof { a: 1 }; type R = readonly number[]; 1")).toBe(1)
  })

  test("type specifiers named as, and a type-only default import named from", async () => {
    expect(await value('import { type as } from "missing"; 1')).toBe(1)
    expect(await value('import { type as as B } from "missing"; 1')).toBe(1)
    expect(await value('import { type as as as } from "missing"; 1')).toBe(1)
    // `{ type as x }` and `{ type as as }` import the value `type`.
    expect(await value('import { type as x } from "mod"; x')).toBe(2)
    expect(await value('import { type as as } from "mod"; as')).toBe(2)
    expect(await value('const as = 1; export { type as }; 1')).toBe(1)
    expect(await value('import type from from "missing"; 1')).toBe(1)
    expect(await value('import type from "mod"; type.a')).toBe(1)
  })

  test("method text skips comments between TypeScript modifiers", async () => {
    expect(await value("class C { public /* c */ static foo() { return 1 } }; C.foo.toString()")).toBe("foo() { return 1 }")
    expect(await value("class C { static /* c */ public foo() { return 1 } }; C.foo.toString()")).toBe("foo() { return 1 }")
    expect(await value("class C { public static // c\n foo() { return 1 } }; C.foo.toString()")).toBe("foo() { return 1 }")
  })

  test("definite assignment, this parameters, and class method signatures", async () => {
    expect(await kind("declare let x ~: number")).toBe("ParseError")
    expect(await value("declare let x!: number; 1")).toBe(1)
    expect(await kind("function f(this: any, this: any) {}")).toBe("ParseError")
    expect(await kind("function f(x: number, this: any) {}")).toBe("ParseError")
    expect(await value("function f(this: any, x: number) { return x }; f(2)")).toBe(2)
    expect(await value("class A { m(x: number): number; m(x: any) { return x } }; new A().m(5)")).toBe(5)
    expect(await value("class A { static m(): number; static m() { return 9 } }; A.m()")).toBe(9)
    expect(await value("class A { get v(): number; get v() { return 1 } }; new A().v")).toBe(1)
    expect(await value("class A { constructor(x: number); constructor(x: any) { this.x = x } x: any }; new A(3).x")).toBe(3)
    expect(await value("class A { declare m(): void; n() { return 2 } }; new A().n()")).toBe(2)
    expect(await kind("abstract class A { abstract m(): void {} }")).toBe("ParseError")
    expect(await kind("class A { constructor(public x: number); constructor(x: any) {} }")).toBe("UnsupportedSyntax")
  })

  test("restoring a session can opt its new cells into TypeScript", async () => {
    const jsRt = Runtime.make()
    const session = jsRt.experimental.session({ typescript: true })
    expect(await session.eval("const base: number = 40")).toEqual({ ok: true, value: null, metadata: null })
    const saved = toBytes(session.save())
    const restored = jsRt.experimental.restore(saved, { typescript: true })
    expect(await restored.eval("const more: number = 2; base + more")).toEqual({ ok: true, value: 42, metadata: null })
    expect(await restored.eval("base + 1", { typescript: false })).toEqual({ ok: true, value: 41, metadata: null })
    expect((await jsRt.experimental.restore(saved).eval("const more: number = 2")).ok).toBe(false)
    const tsRt = Runtime.make({ typescript: true })
    expect((await tsRt.experimental.restore(saved, { typescript: false }).eval("const more: number = 2")).ok).toBe(false)
    const effectRt = EffectRuntime.make()
    const effectRestored = await Effect.runPromise(effectRt.experimental.restore(saved, { typescript: true }))
    expect(await Effect.runPromise(effectRestored.eval("const more: number = 2; base + more"))).toEqual({
      ok: true,
      value: 42,
      metadata: null,
    })
  })

  test("a comparison followed by `>=`, `[` or `{` is not an instantiation", async () => {
    expect(await value("let a = 1, b = 2; const r = a < b >= 0; [r, a]")).toEqual([true, 1])
    expect(await value("const a = 1, b = 2; a < b > [0]")).toBe(true)
    expect(await value("const a = 1, b = 2; a < b > {}")).toBe(false)
    expect(await value("type Box<T> = T; const x: Box<number>=1; x")).toBe(1)
    expect(await value("function f<T>(x: T) { return x }; const g = f<number>; g(5)")).toBe(5)
    expect(await value("class B<T> {}; class A extends B<number> implements I<string> {}; new A() instanceof B")).toBe(true)
  })

  test("failed generic arrows, infer constraints and type arguments are tried once per position", () => {
    for (const depth of [25, 50]) {
      for (const code of [
        "async <T>(a = ".repeat(depth) + "1" + ")".repeat(depth),
        "type T = " + "(infer A extends ".repeat(depth) + "B" + " ? 1 : 2)".repeat(depth),
      ]) {
        const parsed = timed(code)
        expect(parsed.ok, code).toBe(true)
        expect(parsed.ms, code).toBeLessThan(1000)
      }
    }
    for (const code of ["a" + " < b".repeat(400), "a < (".repeat(400) + "1" + ")".repeat(400)]) {
      const parsed = timed(code)
      expect(parsed.ok, code).toBe(true)
      expect(parsed.ms, code).toBeLessThan(1000)
    }
  })

  test("only a bare `async` starts an async arrow", async () => {
    for (const code of [
      "const async = { f: (x: any) => x }; async.f(x: number) => x",
      "const async = [(x: any) => x]; async[0](x: number) => x",
      "const async = () => (x: any) => x; async()(x: number) => x",
      "const async: any = () => 1; async!(x: number) => x",
      "const async: any = (x: any) => x; async<number[]>(x: number) => x",
    ]) {
      expect(await kind(code), code).toBe("ParseError")
    }
    expect(await value("const async: any = (x: any) => x; async<number[]>(5)")).toBe(5)
    expect(await value("const f = async (x: number): Promise<number> => x; await f(3)")).toBe(3)
    expect(await value("const f = async <T>(x: T): Promise<T> => x; await f(4)")).toBe(4)
  })

  test("backtracking keeps the private names of the class being parsed", () => {
    for (const code of [
      "class C { static #x = 1 }",
      "class C { readonly #x: number = 1 }",
      "class C { get #x(): number { return 1 } }",
      "class C { m() { const f = (a: number) => a } #y = 1; get() { return this.#y } }",
    ]) {
      expect(parseProgram(code, { typescript: true }).ok, code).toBe(true)
    }
    expect(parseProgram("class C { #y = 1; get() { return this.#z } }", { typescript: true }).ok).toBe(false)
  })

  test("a slash after an object or mapped type divides", async () => {
    expect(await value("const x: any = 20; const a = x as () => { a: number } / 2; a")).toBe(10)
    expect(await value("const x: any = 20; const a = x as () => { a: number } / 2; const b = 4 / 2; [a, b]")).toEqual([10, 2])
    expect(
      await value("const x: any = 20; const a = x as 1 extends 2 ? number : { a: number } / 2; const b = 4 / 2; [a, b]"),
    ).toEqual([10, 2])
    expect(await value("const x: any = 20; const f = (a = x as () => { b: number } / 2, b = 4 / 2) => [a, b]; f()")).toEqual([
      10, 2,
    ])
    expect(await value("const x: any = 20; const a = x as () => { [K in 'a']: number } / 2; a")).toBe(10)
    expect(
      await value("const x: any = 20; const f = (a = x as () => { b: number } / 2, b: number = 4 / 2) => [a, b]; f()"),
    ).toEqual([10, 2])
    expect(await value('interface A { a: number }\n/abc/.test("abc")')).toBe(true)
    expect(await value('type A = { a: number }\n/abc/.test("abc")')).toBe(true)
  })

  test("exponentiation after as and satisfies", async () => {
    expect(await value("const x: any = 3; x as number ** 2")).toBe(9)
    expect(await value("const x = 3; x satisfies number ** 2")).toBe(9)
    expect(await value("const x: any = 2; x as number ** 3 ** 2")).toBe(512)
    expect(await value("const x = [2] as const; x[0] ** 2 as number ** 2")).toBe(16)
  })

  test("interface and type declarations need an identifier name", async () => {
    expect(await value('const interface = "a"; interface in { a: 1 }')).toBe(true)
    expect(await value('const type = "a"; type in { a: 1 }')).toBe(true)
    expect(await value("interface Foo { a: number }; type Foo = number; interface type {}; type get = number; 1")).toBe(1)
    expect(await value("type async = number; type await = number; interface yield {}; 1")).toBe(1)
  })

  test("skipped ambient bodies need matching brackets", async () => {
    for (const code of [
      "declare class A; const x = 1; }",
      "declare enum E; const x = 1; }",
      "declare namespace N; const x = 1; }",
      "declare class A { [ ( ] ) }",
      "declare global { ( }",
    ]) {
      expect(await kind(code), code).toBe("ParseError")
    }
    expect(await value("declare class A { m(x: [number, { a: string }]): void }; declare enum E { A = `${1}` }; 1")).toBe(1)
  })

  test("type declarations in a static block are erased", () => {
    const parsed = parseProgram("class C { static { type T = number; } }", { typescript: true })
    expect(parsed.ok).toBe(true)
    if (!parsed.ok) return
    const cls = parsed.program.body[0]
    expect(cls?.type === "ClassDeclaration" && cls.body.body[0]).toMatchObject({ type: "StaticBlock", body: [] })
    expect(JSON.stringify(parsed.program)).not.toContain("TsErasedStatement")
  })

  test("infer constraints across lines, and keywords as types", async () => {
    expect(await value("type Inferred<T> = T extends infer U\n  extends string ? U : never; 1")).toBe(1)
    expect(await kind("1 satisfies const")).toBe("ParseError")
    expect(await kind("const x = 1 as if")).toBe("ParseError")
    expect(await kind("const f = <const>[1, 2]")).toBe("UnsupportedSyntax")
    expect(await value("const v = [1] as const; type X = NS.default; type Y = NS.const; v[0]")).toBe(1)
    expect(
      await value(
        "type A = void | null | true | false | undefined | typeof globalThis | import('m') | (new () => object)\n" +
          "type B<T> = keyof T | readonly T[] | unique symbol | (T extends infer U ? U : never)\n" +
          "function f(this: any, x: unknown): asserts x is string {}\n" +
          "class C { m(): this { return this } }; type D = abstract new () => object; 1",
      ),
    ).toBe(1)
  })
  test("keyof and readonly accept tuple types", async () => {
    expect(
      await value(
        "type X = keyof [string, number]\n" +
          "type Y = keyof [a: number, b: string]\n" +
          "type Z = keyof [number?]\n" +
          "type R = keyof [number, ...string[]]\n" +
          "const v = 1 as keyof [number, string]\n" +
          "v",
      ),
    ).toBe(1)
  })

  test("instantiation expressions follow tsc binary operators and line breaks", async () => {
    const prefix = "function g<T>(x: T): T { return x }\nconst n = 6\n"
    for (const op of ["*", "/", "%", "**", "&", "|", "^", "<<"]) {
      expect(parseProgram(`${prefix} g<number> ${op} n`, { typescript: true }).ok, op).toBe(true)
      expect(parseProgram(`${prefix} g<number>\n${op} n`, { typescript: true }).ok, `newline ${op}`).toBe(true)
    }
    expect(parseProgram(`${prefix} g<number> <= n`, { typescript: true }).ok).toBe(true)
    expect(parseProgram(`${prefix} g<number>\n<= n`, { typescript: true }).ok).toBe(true)
    for (const op of [">", ">=", ">>", ">>>", "<"]) {
      expect(await kind(`${prefix} g<number> ${op} n`), op).toBe("ParseError")
      expect(await kind(`${prefix} g<number>\n${op} n`), `newline ${op}`).toBe("ParseError")
    }
    expect(await value("const g = 10, number = 5\nreturn g<number>\n+ number")).toBe(false)
    expect(await value("const g = 10, number = 5\nreturn g<number>\n- number")).toBe(true)
    expect(await kind(`${prefix} g<number>.length`)).toBe("ParseError")
    expect(await kind(`${prefix} g<number>?.call`)).toBe("ParseError")
    expect(await kind(`${prefix} g<number>?.()`)).toBe("ok")
    expect(await kind(`${prefix} g<number>?.[0]`)).toBe("ok")
    expect(await kind(`${prefix} g<number>?.<number>(n)`)).toBe("ok")
    expect(parseProgram(`${prefix} g<number>\nas\nany`, { typescript: true }).ok).toBe(true)
    expect(parseProgram(`${prefix} g<number>\nsatisfies(1)`, { typescript: true }).ok).toBe(true)
    expect(parseProgram(`${prefix} g<number>\nas = 5`, { typescript: true }).ok).toBe(true)
    expect(parseProgram(`${prefix} g<number> as any`, { typescript: true }).ok).toBe(true)
    expect(await kind(`${prefix} g<number>\nas any`)).toBe("ParseError")
  })

  test("valid TypeScript line breaks in types and predicates", async () => {
    expect(await value("declare const s: unique\nsymbol\nconst v = 1\nv")).toBe(1)
    expect(await value("type T<X> = X extends infer\nU ? U : never\nconst v = 2\nv")).toBe(2)
    expect(await kind("function f(x: unknown): asserts x\nis string {}\nf(1)")).toBe("ok")
    expect(await kind("function f(x: unknown): asserts\nx is string {}")).toBe("ParseError")
    expect(await kind("function f(x: unknown): x\nis string { return true }")).toBe("ParseError")
    expect(await value("type D = abstract\nnew () => object\nconst v = 3\nv")).toBe(3)
  })

  test("class modifiers separated by a newline are field names", async () => {
    for (const modifier of ["public", "private", "protected", "readonly"]) {
      expect(
        await value(`class A { ${modifier}\nx: number = 1 }\nconst a = new A()\nconst r = ["${modifier}" in a, a.x]\nr`),
        modifier,
      ).toEqual([true, 1])
    }
    expect(
      await value(
        'class A { public\nm(): number { return 1 } }\nconst a = new A()\nconst r = ["public" in a, a.m()]\nr',
      ),
    ).toEqual([true, 1])
    expect(await value('class A { static\nx: number = 1 }\nconst r = [A.x, "static" in new A()]\nr')).toEqual([1, false])
    expect(
      await value('class A { static\nstatic\nx = 1 }\nconst a = new A()\nconst r = ["static" in A, "static" in a, a.x]\nr'),
    ).toEqual([true, false, 1])
  })

  test("use strict after erased statements enables strict mode", async () => {
    const erased = [
      "type X = number",
      "interface I {}",
      "declare const x: number",
      "namespace N { type T = number }",
      'import type { A } from "m"',
    ]
    for (const decl of erased) {
      expect(await kind(`${decl}\n"use strict"\nreturn 010`), decl).toBe("ParseError")
    }
    const bodies = [
      'function f() { type X = number; "use strict"; return 010 }\nf()',
      'const f = () => { type X = number; "use strict"; return 010 }\nf()',
      'function* f() { type X = number; "use strict"; return 010 }\nf().next().value',
      'const o = { m() { type X = number; "use strict"; return 010 } }\no.m()',
      'class A { m() { type X = number; "use strict"; return 010 } }\nnew A().m()',
    ]
    for (const body of bodies) {
      expect(await kind(body), body).toBe("ParseError")
    }
    expect(await value('const x = 1\n"use strict"\nreturn 010')).toBe(8)
    expect(await value('function f() { const x = 1; "use strict"; return 010 }\nf()')).toBe(8)
    expect(await kind('"\\01"\ntype X = 1\n"use strict"\nvar a = 1')).toBe("ParseError")
    expect(await kind('function f() { "\\01"; type X = 1; "use strict"; }\nf()')).toBe("ParseError")
    expect(await kind('function f(): void;\n"use strict"\nreturn 010')).toBe("ParseError")
    expect(await kind('function g() {\nfunction f(): void;\n"use strict";\nreturn 010\n}\ng()')).toBe("ParseError")
    expect(await value('async function f(): Promise<void>;\n"use strict";\nreturn 7')).toBe(7)
    expect(await kind("(a, a) => { namespace N { const x = 1 } }")).toBe("ParseError")
    expect(
      await value(
        "type Box<T> = T\ndeclare const g = (a: number): number => { return a as Box<number> / 2 }\nconst v = 1\nv",
      ),
    ).toBe(1)
    expect(
      await value("function f() { declare const g = (a: number): number => { return a! / 2 }; return 1 }\nf()"),
    ).toBe(1)
  })

  test("strict-directive lookahead stays linear and skips function bodies", () => {
    const depth = 25
    const shapes = [
      '"a" + f(function(){'.repeat(depth) + "1" + "})".repeat(depth),
      'import("m").then(() => {'.repeat(depth) + "1" + "})".repeat(depth),
      "module.exports = function(){".repeat(depth) + "1" + "}".repeat(depth),
      "type(() => {".repeat(depth) + "1" + "})".repeat(depth),
      "declare const x = function(){".repeat(depth) + "1" + "}".repeat(depth),
    ]
    for (const code of shapes) {
      const parsed = timed(code)
      expect(parsed.ok, code).toBe(true)
      expect(parsed.ms, code).toBeLessThan(500)
    }
  })

  test("non-erasable namespace bodies are rejected", async () => {
    const rejected = [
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
      'namespace X { declare module "m"; }',
      'namespace X { declare module "m" }',
      'namespace X { module "m" {} }',
    ]
    for (const code of rejected) {
      expect(await kind(code), code).toBe("UnsupportedSyntax")
    }
    const erased = [
      "namespace X {}",
      "namespace X { export type T = number; export interface I { x: T } }",
      "namespace X { declare type T = number; declare interface I {} }",
      "namespace X { export declare type T = number; export declare interface I {} }",
      "namespace X { namespace Y { export type T = number } }",
      "namespace X { declare namespace Y { type T = number } }",
      'namespace X { import type { A } from "m" }',
      "namespace X { declare const enum E { A } }",
      "namespace X { export declare const enum E { A } }",
      "namespace X { declare namespace Y { const enum E { A } } }",
      "namespace X { declare namespace Y { namespace Z { const enum E { A } } } }",
      "namespace X { declare global {} }",
      "namespace X { declare global { interface Foo {} } }",
      'namespace X { declare module "m" {} }',
    ]
    for (const code of erased) {
      expect(await kind(code), code).toBe("ok")
    }
  })

  test("export default interface is erased and export import is unsupported", async () => {
    expect(await value("export default interface A { x: number }\nreturn 1")).toBe(1)
    expect(await value("export default\ninterface A<T> extends B<T> { x: T }\nreturn 2")).toBe(2)
    expect(await kind("export import A = B.C\nreturn 1")).toBe("UnsupportedSyntax")
    expect(await kind('export import A = require("m")\nreturn 1')).toBe("UnsupportedSyntax")
    expect(await value("export default interface\nA { x: number }\nreturn 1")).toBe(1)
    expect(await value("export default\ninterface\nA { x: number }\nreturn 2")).toBe(2)
    expect(await kind("export default interface { x: number }")).toBe("ParseError")
    expect(await kind("const interface = 1\nexport default\ninterface")).toBe("ParseError")
    expect(await kind("export import type A = B.C\nreturn 1")).toBe("UnsupportedSyntax")
    expect(await kind("export import type = B.C\nreturn 1")).toBe("UnsupportedSyntax")
    expect(await kind('export import type A = require("m")\nreturn 1')).toBe("UnsupportedSyntax")
  })

  test("skipped bodies and parameter lists reset regexp state after TS terminators", async () => {
    for (const code of [
      'declare const g = (a: number): number => { return a! / 2 }\n"use strict"\nreturn 010',
      'declare const g = (a: number): number => { return a as Box<number> / 2 }\n"use strict"\nreturn 010',
      'declare const g = (a: number): number => { return a as void / 2 }\n"use strict"\nreturn 010',
      'function f(x = a! / 2): void;\n"use strict"\nreturn 010',
      'function f(a, a) { declare const g = (x: number): number => { return x! / 2 }; "use strict"; return [a, this === undefined] }\nreturn f(1, 2)',
      'declare class C { m(x = a! / 2): void }\n"use strict"\nreturn 010',
      'declare namespace N { const g = (x: number) => { return x! / 2 } }\n"use strict"\nreturn 010',
      'declare const g = (a: number): number => { return a > /\\(/.source.length ? 1 : 0 }\n"use strict"\nreturn 010',
      'declare const g = (a: number): number => { return void /[)]/ }\n"use strict"\nreturn 010',
    ]) {
      expect(await kind(code), code).toBe("ParseError")
    }
    expect(
      await value(
        'declare module "m" { const x = a > /}/; const s = "/; const leaked = 42; //"; }\nreturn typeof leaked',
      ),
    ).toBe("undefined")
    expect(
      await value(
        'declare namespace N { const x = void /}/; const s = "/; const leaked = 42; //"; }\nreturn typeof leaked',
      ),
    ).toBe("undefined")
    expect(await value("declare class C { m(x = void /[)]/): void }\nreturn 1")).toBe(1)
  })

  test("asserts predicates need their name and is clause on the same base line", async () => {
    expect(await kind("interface I { f(x: unknown): asserts x\nis: number }")).toBe("ParseError")
    expect(await kind("function f(x: unknown): asserts x\nis: number {}")).toBe("ParseError")
    expect(await kind("function f(x: unknown): asserts x\nis string {}\nf(1)")).toBe("ok")
    expect(await value("type asserts = number\nfunction f(): asserts { return 1 }\nreturn f()")).toBe(1)
    expect(await value("function f(asserts: unknown): asserts is string { return typeof asserts === 'string' }\nreturn f('a')")).toBe(true)
  })

  test("namespace re-export forms are unsupported while type aliases erase", async () => {
    for (const code of [
      "namespace X { export type { A } }",
      'namespace X { export type * from "m" }',
      "namespace X { export { type A } }",
      'namespace X { export { type A } from "m" }',
    ]) {
      expect(await kind(code), code).toBe("UnsupportedSyntax")
    }
    for (const code of [
      "namespace X { export type T = number }",
      "namespace X { export interface I { x: number } }",
      "namespace X { declare const enum E { A } }",
    ]) {
      expect(await kind(code), code).toBe("ok")
    }
  })

  test("wrapped use strict strings are not directives", async () => {
    for (const code of [
      '"use strict" as string\nreturn 010',
      '"use strict"!\nreturn 010',
      '"use strict" satisfies string\nreturn 010',
      'function f() { "use strict" as string; return 010 }\nf()',
      'function f() { "use strict"!; return 010 }\nf()',
      'function f() { "use strict" satisfies string; return 010 }\nf()',
    ]) {
      expect(await value(code), code).toBe(8)
    }
    for (const expr of ["as string", "!", "satisfies string"]) {
      const parsed = parseProgram(`"use strict" ${expr}\nreturn 1`, { typescript: true })
      expect(parsed.ok, expr).toBe(true)
      if (!parsed.ok) continue
      expect((parsed.program.body[0] as { directive?: string }).directive, expr).toBeUndefined()
    }
    const strict = parseProgram('type X = 1\n"use strict"\nreturn 1', { typescript: true })
    expect(strict.ok).toBe(true)
    if (strict.ok) expect(strict.program.body[0]).toMatchObject({ directive: "use strict" })
  })
})
