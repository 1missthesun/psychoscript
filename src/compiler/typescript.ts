import { Parser, TokenType, tokTypes, type Options, type Position, type Program } from "acorn"
import { formatLocation, type Diagnostic } from "../runtime/model.js"

let atToken: TokenType | undefined
const getAtToken = (): TokenType => (atToken ??= new (TokenType as unknown as new (label: string) => TokenType)("@"))
const ERASED_STATEMENT = "TsErasedStatement"
/** Marks the FunctionExpression of a body-less class method signature, which parseClassElement then erases. */
const SIGNATURE = "tsSignature"
/** Marks an expression unwrapped from a TypeScript wrapper (`as`, `satisfies`, `!`), which is not a directive. */
const TS_WRAPPED = Symbol("tsWrapped")

/** Thrown inside the TypeScript parser when a valid non-erasable TypeScript construct is encountered. */
class UnsupportedTsError extends Error {
  constructor(
    message: string,
    readonly loc: Position,
  ) {
    super(message)
  }
}

const unsupportedTsDiagnostic = (message: string, loc: Position): Diagnostic => {
  const location = { line: loc.line, column: loc.column + 1 }
  return {
    kind: "UnsupportedSyntax",
    message: `SyntaxError: ${message}${formatLocation(location)}`,
    location,
  }
}

const TS_UNSUPPORTED = {
  enum: "TypeScript enums are not supported. Use a plain object instead.",
  namespace: "TypeScript namespaces with runtime values are not supported.",
  parameterProperty:
    "TypeScript parameter properties are not supported. Declare and assign the field in the constructor instead.",
  decorator: "Decorators are not supported.",
  importEquals: "TypeScript 'import =' declarations are not supported.",
  exportAssignment: "TypeScript 'export =' declarations are not supported.",
  angleBracketAssertion: "Angle-bracket type assertions are not supported. Use 'as' instead.",
} as const

// Acorn's internal Parser methods and fields are not declared on its public .d.ts, so we type the exact subset
// used by our Parser.extend plugin (acorn is pinned to 8.16.0).
// eslint-disable-next-line @typescript-eslint/no-explicit-any
type AnyNode = Record<string, any>

interface AcornScope {
  flags: number
  var: Array<string>
  lexical: Array<string>
  functions: Array<string>
}

interface AcornPrivateName {
  declared: Record<string, unknown>
  used: Array<AnyNode>
}

interface AcornParserState {
  pos: number
  curLine: number
  lineStart: number
  start: number
  end: number
  startLoc: Position
  endLoc: Position
  lastTokStart: number
  lastTokEnd: number
  lastTokStartLoc: Position
  lastTokEndLoc: Position
  type: TokenType
  value: unknown
  containsEsc: boolean
  exprAllowed: boolean
  strict: boolean
  potentialArrowAt: number
  potentialArrowInForAwait: boolean
  awaitIdentPos: number
  awaitPos: number
  yieldPos: number
  context: Array<unknown>
  labels: Array<unknown>
  undefinedExports: Record<string, AnyNode>
  scopeStack: Array<AcornScope>
  /** Acorn's parseClass keeps the frame it pushed, so frames are rolled back in place rather than replaced. */
  privateNames: Array<{ frame: AcornPrivateName; used: number; declared: Record<string, unknown> }>
}

interface AcornInternals {
  options: Options
  input: string
  pos: number
  curLine: number
  lineStart: number
  start: number
  end: number
  startLoc: Position
  endLoc: Position
  lastTokStart: number
  lastTokEnd: number
  lastTokStartLoc: Position
  lastTokEndLoc: Position
  type: TokenType
  value: unknown
  containsEsc: boolean
  exprAllowed: boolean
  strict: boolean
  potentialArrowAt: number
  potentialArrowInForAwait: boolean
  awaitIdentPos: number
  awaitPos: number
  yieldPos: number
  context: Array<unknown>
  labels: Array<unknown>
  undefinedExports: Record<string, AnyNode>
  scopeStack: Array<AcornScope>
  privateNameStack: Array<AcornPrivateName>
  treatFunctionsAsVar: boolean
  next(ignoreEscapeSequenceInKeyword?: boolean): void
  nextToken(): void
  finishToken(type: TokenType, val?: unknown): void
  eat(type: TokenType): boolean
  eatContextual(name: string): boolean
  isContextual(name: string): boolean
  expect(type: TokenType): void
  expectContextual(name: string): void
  semicolon(): void
  canInsertSemicolon(): boolean
  afterTrailingComma(tokType: TokenType, notNext?: boolean): boolean
  startNode(): AnyNode
  startNodeAt(pos: number, loc: Position): AnyNode
  finishNode(node: AnyNode, type: string): AnyNode
  raise(pos: number, message: string): never
  raiseRecoverable(pos: number, message: string): void
  unexpected(pos?: number): never
  enterScope(flags: number): void
  exitScope(): void
  checkLValSimple(expr: AnyNode, bindingType?: number, checkClashes?: Record<string, boolean> | false): void
  checkLValPattern(expr: AnyNode, bindingType?: number, checkClashes?: Record<string, boolean> | false): void
  checkUnreserved(node: AnyNode): void
  checkLocalExport(id: AnyNode): void
  checkExport(exports: Record<string, boolean> | undefined, name: unknown, pos: number): void
  checkYieldAwaitInDefaultParams(): void
  isAsyncFunction(): boolean
  isClassElementNameStart(): boolean
  parseTopLevel(node: AnyNode): AnyNode
  parseStatement(context: string | null, topLevel?: boolean, exports?: Record<string, boolean>): AnyNode
  initialContext(): Array<unknown>
  strictDirective(start: number): boolean
  adaptDirectivePrologue(statements: Array<AnyNode>): void
  parseExpression(noIn?: boolean, refDestructuringErrors?: AnyNode): AnyNode
  parseMaybeAssign(forInit?: boolean, refDestructuringErrors?: AnyNode | null, afterLeftParse?: unknown): AnyNode
  parseMaybeConditional(forInit?: boolean, refDestructuringErrors?: AnyNode | null): AnyNode
  parseExprOps(forInit?: boolean, refDestructuringErrors?: AnyNode | null): AnyNode
  checkExpressionErrors(refDestructuringErrors?: AnyNode | null, andThrow?: boolean): boolean
  parseExprOp(left: AnyNode, leftStartPos: number, leftStartLoc: Position, minPrec: number, forInit?: boolean): AnyNode
  parseMaybeUnary(refDestructuringErrors: AnyNode | null, sawUnary: boolean, incDec: boolean, forInit?: boolean): AnyNode
  buildBinary(startPos: number, startLoc: Position, left: AnyNode, right: AnyNode, op: string, logical: boolean): AnyNode
  parseExprSubscripts(refDestructuringErrors?: AnyNode | null, forInit?: boolean): AnyNode
  parseSubscripts(base: AnyNode, startPos: number, startLoc: Position, noCalls?: boolean, forInit?: boolean): AnyNode
  parseSubscript(
    base: AnyNode,
    startPos: number,
    startLoc: Position,
    noCalls: boolean,
    maybeAsyncArrow: boolean,
    optionalChained: boolean,
    forInit: boolean,
  ): AnyNode
  parseExprAtom(refDestructuringErrors?: AnyNode | null, forInit?: boolean, forNew?: boolean): AnyNode
  parseExprList(close: TokenType, allowTrailingComma: boolean, allowEmpty: boolean, refDestructuringErrors?: AnyNode): Array<AnyNode>
  parseParenAndDistinguishExpression(canBeArrow: boolean, forInit?: boolean): AnyNode
  parseArrowExpression(node: AnyNode, params: Array<AnyNode>, isAsync: boolean, forInit?: boolean): AnyNode
  parseIdent(liberal?: boolean): AnyNode
  parsePropertyValue(
    prop: AnyNode,
    isPattern: boolean,
    isGenerator: boolean,
    isAsync: boolean,
    startPos: number,
    startLoc: Position,
    refDestructuringErrors: AnyNode,
    containsEsc: boolean,
  ): void
  parseMethod(isGenerator: boolean, isAsync: boolean, allowDirectSuper?: boolean): AnyNode
  parseFunction(node: AnyNode, statement: number, allowExpressionBody?: boolean, isAsync?: boolean, forInit?: boolean): AnyNode
  parseFunctionParams(node: AnyNode): void
  parseFunctionBody(node: AnyNode, isArrowFunction?: boolean, isMethod?: boolean, forInit?: boolean): void
  initFunction(node: AnyNode): void
  parseBindingAtom(): AnyNode
  parseBindingListItem(param: AnyNode): AnyNode
  parseRestBinding(): AnyNode
  parseMaybeDefault(startPos: number, startLoc: Position, left?: AnyNode): AnyNode
  parseVarId(decl: AnyNode, kind: string): void
  parseClass(node: AnyNode, isStatement: boolean | string): AnyNode
  parseClassId(node: AnyNode, isStatement: boolean | string): void
  parseClassSuper(node: AnyNode): void
  parseClassElement(constructorAllowsSuper: boolean): AnyNode | null
  parseClassElementName(element: AnyNode): void
  parseClassMethod(method: AnyNode, isGenerator: boolean, isAsync: boolean, allowsDirectSuper: boolean): AnyNode
  parseClassField(field: AnyNode): AnyNode
  parseClassStaticBlock(node: AnyNode): AnyNode
  parseImport(node: AnyNode): AnyNode
  parseImportSpecifier(): AnyNode
  parseImportDefaultSpecifier(): AnyNode
  parseImportNamespaceSpecifier(): AnyNode
  parseExport(node: AnyNode, exports?: Record<string, boolean>): AnyNode
  parseExportSpecifier(exports?: Record<string, boolean>): AnyNode
  parseModuleExportName(): AnyNode
  parseWithClause(): Array<AnyNode>
  parseBlock(createNewLexicalScope?: boolean, node?: AnyNode, exitStrict?: boolean): AnyNode
  parseSwitchStatement(node: AnyNode): AnyNode
  parseCatchClauseParam(): AnyNode
  getTokenFromCode(code: number): void
  shouldParseExportStatement(): boolean
}

// Acorn's binding constants (matching acorn 8.16.0).
const BIND_VAR = 1
const BIND_LEXICAL = 2
const BIND_FUNCTION = 3
const BIND_SIMPLE_CATCH = 4
const FUNC_STATEMENT = 1
const FUNC_HANGING_STATEMENT = 2
const FUNC_NULLABLE_ID = 4
const SCOPE_FUNCTION = 2
const SCOPE_ASYNC = 4
const SCOPE_GENERATOR = 8
const SCOPE_SUPER = 64
const SCOPE_DIRECT_SUPER = 128
const SCOPE_SIMPLE_CATCH = 32

const functionFlags = (async: boolean, generator: boolean) =>
  SCOPE_FUNCTION | (async ? SCOPE_ASYNC : 0) | (generator ? SCOPE_GENERATOR : 0)

const lineBreakRe = /[\r\n\u2028\u2029]/

const CLASS_MODIFIERS = new Set(["public", "private", "protected", "readonly", "override", "abstract", "declare", "static"])
const PARAM_MODIFIERS = new Set(["public", "private", "protected", "readonly", "override"])

const TYPE_DECLARATION_STARTERS = new Set([
  "const",
  "let",
  "var",
  "function",
  "async",
  "class",
  "abstract",
  "interface",
  "type",
  "enum",
  "namespace",
  "module",
  "global",
])

// Tokens that may immediately follow a TSInstantiationExpression `expr<T>` without making `<` a comparison. Tokens
// that start an expression (`{`, `[`) are left out, and so is `=`: as tsc does, a `>=` never closes type arguments in
// an expression, so `a < b >= 0`, which tsEatGt splits into `>` and `=`, stays a comparison. Property access (but not
// an optional call or index) is rejected after an instantiation expression, while `as`/`satisfies` are accepted even
// after a line break.
const isInstantiationFollower = (
  type: TokenType,
  value: unknown,
  canInsertSemi: boolean,
  optionalChainStartsCallOrIndex: boolean,
): boolean => {
  if (type === tokTypes.dot) return false
  if (type === tokTypes.questionDot) return optionalChainStartsCallOrIndex
  if (
    type === tokTypes.eof ||
    type === tokTypes.semi ||
    type === tokTypes.comma ||
    type === tokTypes.parenR ||
    type === tokTypes.bracketR ||
    type === tokTypes.braceR ||
    type === tokTypes.colon ||
    type === tokTypes.question ||
    type === tokTypes.equality ||
    type === tokTypes.logicalAND ||
    type === tokTypes.logicalOR ||
    type === tokTypes.coalesce ||
    type === tokTypes._in ||
    type === tokTypes._instanceof ||
    type === tokTypes.star ||
    type === tokTypes.slash ||
    type === tokTypes.modulo ||
    type === tokTypes.starstar ||
    type === tokTypes.bitwiseAND ||
    type === tokTypes.bitwiseOR ||
    type === tokTypes.bitwiseXOR ||
    (type === tokTypes.bitShift && value === "<<") ||
    (type === tokTypes.relational && value === "<=")
  ) {
    return true
  }
  if (type === tokTypes.name && (value === "as" || value === "satisfies")) return true
  if (!canInsertSemi) return false
  // Even after a line break, tsc still reads these as comparison operators (or rejects them), so `expr<T>` is not an
  // instantiation expression before them.
  if (type === tokTypes.plusMin) return false
  if (type === tokTypes.relational && value !== "<=") return false
  if (type === tokTypes.bitShift && value !== "<<") return false
  if (type === tokTypes.assign && (value === ">>=" || value === ">>>=")) return false
  return true
}

// Tokens that continue a string expression across a line break, so a leading string before one is not a directive
// (and the statement scanning stops instead of assuming an ASI-closed directive).
const LINE_BREAK_EXPRESSION_CONTINUATIONS = new Set([
  tokTypes.parenL,
  tokTypes.bracketL,
  tokTypes.backQuote,
  tokTypes.dot,
  tokTypes.questionDot,
  tokTypes.plusMin,
  tokTypes.star,
  tokTypes.slash,
  tokTypes.modulo,
  tokTypes.starstar,
  tokTypes.logicalAND,
  tokTypes.logicalOR,
  tokTypes.coalesce,
  tokTypes.question,
  tokTypes.equality,
  tokTypes.relational,
  tokTypes.bitShift,
  tokTypes.bitwiseAND,
  tokTypes.bitwiseOR,
  tokTypes.bitwiseXOR,
  tokTypes._in,
  tokTypes._instanceof,
  tokTypes.comma,
  tokTypes.eq,
  tokTypes.assign,
])

const CLOSING_BRACKETS = new Map([
  [tokTypes.braceL, tokTypes.braceR],
  [tokTypes.dollarBraceL, tokTypes.braceR],
  [tokTypes.parenL, tokTypes.parenR],
  [tokTypes.bracketL, tokTypes.bracketR],
])

const isMemberNameFollowNotModifier = (type: TokenType, value: unknown): boolean =>
  type === tokTypes.parenL ||
  type === tokTypes.eq ||
  type === tokTypes.colon ||
  type === tokTypes.question ||
  type === tokTypes.semi ||
  type === tokTypes.braceR ||
  (type === tokTypes.prefix && value === "!") ||
  (type === tokTypes.relational && value === "<")

const tsPlugin = (Base: typeof Parser): typeof Parser => {
  const atTok = getAtToken()
  const Super = Base as unknown as new (...args: Array<unknown>) => AcornInternals

  class TsParser extends Super {
    tsInConstructorParams = false
    tsInAmbient = false
    /** Whether the type being skipped is a conditional type's `extends` operand, where no conditional type may start. */
    tsNoConditional = false
    /** Where the conditional consequent being parsed starts, or the expression body of an arrow that starts one. */
    tsConsequentStart = -1
    /** Whether the `(` at each scanned position may start an arrow that needs TypeScript parsing (see tsScanParens). */
    tsParenArrow = new Map<number, boolean>()
    /** Arrow attempts that already failed, so nested parentheses are never re-tried exponentially. */
    tsArrowFailed = new Set<string>()
    /** Positions where a `(` is known not to start a function type. */
    tsFnTypeFailed = new Set<number>()
    /** `infer X extends` constraints that already failed, by position and whether they are in an `extends` operand. */
    tsInferFailed = new Set<string>()
    /** Positions of a `<` known not to start type arguments in a type, and in an expression. */
    tsTypeArgsFailed = new Set<number>()
    tsExprTypeArgsFailed = new Set<number>()
    /** Whether the class method parseMethod is about to parse may, or must, be a body-less signature. */
    tsMethodSignature: "none" | "allowed" | "required" = "none"
    /** Whether a strict-directive scan is active, so function body blocks are skipped instead of parsed. */
    tsScanningStrictDirectives = false

    tsUnsupported(message: string, loc: Position = this.startLoc): never {
      throw new UnsupportedTsError(message, loc)
    }

    tsErased(): AnyNode {
      return { type: ERASED_STATEMENT, start: this.start, end: this.start }
    }

    tsHasLineBreakBefore(): boolean {
      return lineBreakRe.test(this.input.slice(this.lastTokEnd, this.start))
    }

    tsSaveState(): AcornParserState {
      return {
        pos: this.pos,
        curLine: this.curLine,
        lineStart: this.lineStart,
        start: this.start,
        end: this.end,
        startLoc: this.startLoc,
        endLoc: this.endLoc,
        lastTokStart: this.lastTokStart,
        lastTokEnd: this.lastTokEnd,
        lastTokStartLoc: this.lastTokStartLoc,
        lastTokEndLoc: this.lastTokEndLoc,
        type: this.type,
        value: this.value,
        containsEsc: this.containsEsc,
        exprAllowed: this.exprAllowed,
        strict: this.strict,
        potentialArrowAt: this.potentialArrowAt,
        potentialArrowInForAwait: this.potentialArrowInForAwait,
        awaitIdentPos: this.awaitIdentPos,
        awaitPos: this.awaitPos,
        yieldPos: this.yieldPos,
        context: this.context.slice(),
        labels: this.labels.slice(),
        undefinedExports: Object.assign(Object.create(null), this.undefinedExports),
        scopeStack: this.scopeStack.map((s) => ({
          flags: s.flags,
          var: s.var.slice(),
          lexical: s.lexical.slice(),
          functions: s.functions.slice(),
        })),
        privateNames: this.privateNameStack.map((frame) => ({
          frame,
          used: frame.used.length,
          declared: Object.assign(Object.create(null), frame.declared),
        })),
      }
    }

    tsRestoreState(s: AcornParserState): void {
      this.pos = s.pos
      this.curLine = s.curLine
      this.lineStart = s.lineStart
      this.start = s.start
      this.end = s.end
      this.startLoc = s.startLoc
      this.endLoc = s.endLoc
      this.lastTokStart = s.lastTokStart
      this.lastTokEnd = s.lastTokEnd
      this.lastTokStartLoc = s.lastTokStartLoc
      this.lastTokEndLoc = s.lastTokEndLoc
      this.type = s.type
      this.value = s.value
      this.containsEsc = s.containsEsc
      this.exprAllowed = s.exprAllowed
      this.strict = s.strict
      this.potentialArrowAt = s.potentialArrowAt
      this.potentialArrowInForAwait = s.potentialArrowInForAwait
      this.awaitIdentPos = s.awaitIdentPos
      this.awaitPos = s.awaitPos
      this.yieldPos = s.yieldPos
      this.context = s.context
      this.labels = s.labels
      this.undefinedExports = s.undefinedExports
      this.scopeStack = s.scopeStack
      this.privateNameStack.length = s.privateNames.length
      s.privateNames.forEach((saved, index) => {
        this.privateNameStack[index] = saved.frame
        saved.frame.used.length = saved.used
        for (const name of Object.keys(saved.frame.declared)) {
          if (!(name in saved.declared)) delete saved.frame.declared[name]
        }
        Object.assign(saved.frame.declared, saved.declared)
      })
    }

    tsTryParse<T>(fn: () => T): { ok: true; value: T } | { ok: false } {
      const state = this.tsSaveState()
      try {
        return { ok: true, value: fn() }
      } catch (error) {
        this.tsRestoreState(state)
        if (error instanceof UnsupportedTsError) throw error
        if (error instanceof SyntaxError) return { ok: false }
        throw error
      }
    }

    tsLookAhead<T>(fn: () => T): T {
      const state = this.tsSaveState()
      try {
        return fn()
      } finally {
        this.tsRestoreState(state)
      }
    }

    override getTokenFromCode(code: number): void {
      if (code === 64) {
        ++this.pos
        this.finishToken(atTok)
        return
      }
      super.getTokenFromCode(code)
    }

    tsIsLt(): boolean {
      return this.type === tokTypes.relational && this.value === "<"
    }

    tsIsGt(): boolean {
      if (this.type === tokTypes.relational && (this.value === ">" || this.value === ">=")) return true
      if (this.type === tokTypes.bitShift && (this.value === ">>" || this.value === ">>>")) return true
      if (this.type === tokTypes.assign && (this.value === ">>=" || this.value === ">>>=")) return true
      return false
    }

    tsEatGt(): boolean {
      if (this.type === tokTypes.relational && this.value === ">") {
        // A type never ends right before a regular expression: `x as Box<number> / 2` divides.
        this.exprAllowed = false
        this.next()
        return true
      }
      if (!this.tsIsGt()) return false
      const nextPos = this.start + 1
      this.lastTokStart = this.start
      this.lastTokEnd = nextPos
      this.lastTokStartLoc = this.startLoc
      this.lastTokEndLoc = { line: this.startLoc.line, column: this.startLoc.column + 1 }
      this.pos = nextPos
      this.exprAllowed = false
      this.nextToken()
      return true
    }

    tsExpectGt(): void {
      if (!this.tsEatGt()) this.unexpected()
    }

    tsIsIdentOrKeyword(): boolean {
      return this.type === tokTypes.name || this.type.keyword !== undefined
    }

    // --- Type Grammar ---

    tsSkipTypeAnnotation(): void {
      if (this.eat(tokTypes.colon)) this.tsSkipType()
    }

    tsSkipReturnType(): void {
      if (this.eat(tokTypes.colon)) this.tsSkipTypeOrPredicate()
    }

    tsSkipTypeOrPredicate(): void {
      // `x is T` or `this is T` (checked before `asserts x` so a parameter named `asserts` parses as `asserts is T`,
      // matching tsc).
      if (this.type === tokTypes._this || this.type === tokTypes.name) {
        const isPred = this.tsLookAhead(() => {
          this.next()
          return this.isContextual("is") && !this.containsEsc && !this.tsHasLineBreakBefore()
        })
        if (isPred) {
          this.next()
          this.next()
          this.tsSkipType()
          return
        }
      }
      // `asserts x [is T]` or `asserts this [is T]`
      if (
        this.isContextual("asserts") &&
        !this.containsEsc &&
        this.tsLookAhead(() => {
          this.next()
          return (
            !this.tsHasLineBreakBefore() && (this.type === tokTypes._this || this.type === tokTypes.name)
          )
        })
      ) {
        this.next() // asserts
        this.next() // x / this
        if (this.isContextual("is") && !this.containsEsc) {
          this.next()
          this.tsSkipType()
        }
        return
      }
      this.tsSkipType()
    }

    tsSkipType(allowConditional = true): void {
      const outer = this.tsNoConditional
      this.tsNoConditional = !allowConditional
      try {
        if (this.type === tokTypes.parenL) {
          // Parse `(params) => R` once and keep it, instead of looking ahead and parsing the parameters again.
          const start = this.start
          if (!this.tsFnTypeFailed.has(start)) {
            if (this.tsTryParse(() => this.tsSkipFnOrCtorType()).ok) return
            this.tsFnTypeFailed.add(start)
          }
        } else if (this.tsIsFnOrCtorType()) {
          this.tsSkipFnOrCtorType()
          return
        }
        this.tsSkipUnionType()
        if (allowConditional && this.type === tokTypes._extends && !this.tsHasLineBreakBefore()) {
          this.next()
          this.tsSkipType(false)
          this.expect(tokTypes.question)
          this.tsSkipType(true)
          this.expect(tokTypes.colon)
          this.tsSkipType(true)
        }
      } finally {
        this.tsNoConditional = outer
      }
    }

    tsIsFnOrCtorType(): boolean {
      if (this.type === tokTypes._new || this.tsIsLt()) return true
      if (this.isContextual("abstract") && !this.containsEsc) {
        return this.tsLookAhead(() => {
          this.next()
          return this.type === tokTypes._new
        })
      }
      return false
    }

    tsSkipTypeParamListTuple(): void {
      this.expect(tokTypes.parenL)
      while (this.type !== tokTypes.parenR) {
        if (this.eat(tokTypes.ellipsis)) {
          this.tsSkipTypeParamBinding()
          if (this.eat(tokTypes.colon)) this.tsSkipType()
          this.eat(tokTypes.comma)
          break
        }
        this.tsSkipTypeParamBinding()
        this.eat(tokTypes.question)
        if (this.eat(tokTypes.colon)) this.tsSkipType()
        if (!this.eat(tokTypes.comma)) break
      }
      this.expect(tokTypes.parenR)
    }

    tsSkipTypeParamBinding(): void {
      if (this.type === tokTypes.braceL || this.type === tokTypes.bracketL) {
        this.tsSkipBalanced(this.type)
        return
      }
      if (this.type === tokTypes._this || this.tsIsIdentOrKeyword()) {
        this.next()
        return
      }
      this.unexpected()
    }

    tsSkipFnOrCtorType(): void {
      if (this.isContextual("abstract") && !this.containsEsc) this.next()
      this.eat(tokTypes._new)
      if (this.tsIsLt()) this.tsSkipTypeParameters()
      this.tsSkipTypeParamListTuple()
      this.expect(tokTypes.arrow)
      this.tsSkipTypeOrPredicate()
    }

    tsSkipUnionType(): void {
      this.eat(tokTypes.bitwiseOR)
      this.tsSkipIntersectionType()
      while (this.eat(tokTypes.bitwiseOR)) this.tsSkipIntersectionType()
    }

    tsSkipIntersectionType(): void {
      this.eat(tokTypes.bitwiseAND)
      this.tsSkipTypeOperatorOrHigher()
      while (this.eat(tokTypes.bitwiseAND)) this.tsSkipTypeOperatorOrHigher()
    }

    tsSkipTypeOperatorOrHigher(): void {
      if (this.isContextual("unique") && !this.containsEsc) {
        // `unique symbol`; otherwise `unique` is a type name.
        const isOp = this.tsLookAhead(() => {
          this.next()
          return this.isContextual("symbol") && !this.containsEsc
        })
        if (isOp) {
          this.next()
          this.tsSkipTypeOperatorOrHigher()
          return
        }
      }
      if ((this.isContextual("keyof") || this.isContextual("readonly")) && !this.containsEsc) {
        const isOp = this.tsLookAhead(() => {
          this.next()
          return (
            this.type !== tokTypes.eof &&
            this.type !== tokTypes._extends &&
            this.type !== tokTypes.dot &&
            this.type !== tokTypes.comma &&
            this.type !== tokTypes.parenR &&
            this.type !== tokTypes.bracketR &&
            this.type !== tokTypes.braceR &&
            this.type !== tokTypes.semi &&
            this.type !== tokTypes.bitwiseOR &&
            this.type !== tokTypes.bitwiseAND &&
            this.type !== tokTypes.question &&
            this.type !== tokTypes.colon &&
            this.type !== tokTypes.eq &&
            !this.tsIsGt() &&
            !this.tsIsLt()
          )
        })
        if (isOp) {
          this.next()
          this.tsSkipTypeOperatorOrHigher()
          return
        }
      }
      if (this.isContextual("infer") && !this.containsEsc) {
        const isInfer = this.tsLookAhead(() => {
          this.next()
          return this.type === tokTypes.name
        })
        if (isInfer) {
          this.next()
          this.next()
          const inExtendsOperand = this.tsNoConditional
          const key = `${this.start}:${inExtendsOperand ? 1 : 0}`
          if (this.type === tokTypes._extends && !this.tsInferFailed.has(key)) {
            const hasExtends = this.tsTryParse(() => {
              this.next()
              this.tsSkipType(false)
              // Followed by `?`, the `extends` starts a conditional type on `infer T`, unless none may start here: in
              // `A extends infer T extends U ? X : Y` it is the constraint and the `?` is the outer conditional's.
              if (!inExtendsOperand && this.type === tokTypes.question) this.unexpected()
              return true
            })
            if (!hasExtends.ok) this.tsInferFailed.add(key)
          }
          return
        }
      }
      this.tsSkipPostfixType()
    }

    tsSkipPostfixType(): void {
      this.tsSkipPrimaryType()
      while (!this.tsHasLineBreakBefore() && this.type === tokTypes.bracketL) {
        this.next()
        if (!this.eat(tokTypes.bracketR)) {
          this.tsSkipType()
          this.expect(tokTypes.bracketR)
        }
      }
    }

    tsSkipPrimaryType(): void {
      switch (this.type) {
        case tokTypes.parenL:
          this.next()
          this.tsSkipType()
          this.expect(tokTypes.parenR)
          return
        case tokTypes.braceL:
          this.tsSkipObjectOrMappedType()
          return
        case tokTypes.bracketL:
          this.tsSkipTupleType()
          return
        case tokTypes.backQuote:
          this.tsSkipTemplateLiteralType()
          return
        case tokTypes.string:
        case tokTypes.num:
        case tokTypes._true:
        case tokTypes._false:
        case tokTypes._null:
        case tokTypes._this:
          this.next()
          return
        case tokTypes._void:
          // `void` is an operator in expressions; as a type, `x as void / 2` divides.
          this.exprAllowed = false
          this.next()
          return
        case tokTypes.plusMin:
          if (this.value === "-") {
            this.next()
            if (this.type !== tokTypes.num) this.unexpected()
            this.next()
            return
          }
          this.unexpected()
        case tokTypes._typeof:
          this.next()
          if (this.type === tokTypes._import) {
            this.tsSkipImportType()
            return
          }
          this.tsSkipQualifiedName()
          if (this.tsIsLt() && !this.tsHasLineBreakBefore()) this.tsSkipTypeArguments()
          return
        case tokTypes._import:
          this.tsSkipImportType()
          return
        default:
          // Keywords name a type only after a dot (`NS.default`): `1 satisfies const` is not a type.
          if (this.type === tokTypes.name) {
            const singleWord = this.containsEsc ? undefined : String(this.value)
            const dotted = this.tsSkipQualifiedName()
            const isPrimitiveKeyword =
              !dotted &&
              singleWord !== undefined &&
              (singleWord === "any" ||
                singleWord === "unknown" ||
                singleWord === "never" ||
                singleWord === "boolean" ||
                singleWord === "number" ||
                singleWord === "bigint" ||
                singleWord === "string" ||
                singleWord === "symbol" ||
                singleWord === "object" ||
                singleWord === "undefined")
            const start = this.start
            if (!isPrimitiveKeyword && this.tsIsLt() && !this.tsHasLineBreakBefore() && !this.tsTypeArgsFailed.has(start)) {
              const typeArgs = this.tsTryParse(() => {
                this.tsSkipTypeArguments()
                return true
              })
              if (!typeArgs.ok) this.tsTypeArgsFailed.add(start)
            }
            return
          }
          this.unexpected()
      }
    }

    tsSkipImportType(): void {
      this.expect(tokTypes._import)
      this.expect(tokTypes.parenL)
      this.tsSkipType()
      if (this.eat(tokTypes.comma)) {
        if (this.type !== tokTypes.parenR) {
          this.tsSkipType()
          this.eat(tokTypes.comma)
        }
      }
      this.expect(tokTypes.parenR)
      if (this.eat(tokTypes.dot)) this.tsSkipQualifiedName()
      if (this.tsIsLt() && !this.tsHasLineBreakBefore()) this.tsSkipTypeArguments()
    }

    tsSkipQualifiedName(): boolean {
      if (!this.tsIsIdentOrKeyword()) this.unexpected()
      this.next()
      let dotted = false
      while (this.eat(tokTypes.dot)) {
        dotted = true
        if (!this.tsIsIdentOrKeyword()) this.unexpected()
        this.next()
      }
      return dotted
    }

    tsSkipTemplateLiteralType(): void {
      this.expect(tokTypes.backQuote)
      // Acorn switches lexer context inside template literals; read template chunks and skip ${Type} slots.
      while (this.type !== tokTypes.backQuote) {
        if (this.type === tokTypes.dollarBraceL) {
          this.next()
          this.tsSkipType()
          this.expect(tokTypes.braceR)
        } else if (this.type === tokTypes.template || this.type === tokTypes.invalidTemplate) {
          this.next()
        } else {
          this.unexpected()
        }
      }
      this.expect(tokTypes.backQuote)
    }

    tsSkipTupleType(): void {
      this.expect(tokTypes.bracketL)
      while (!this.eat(tokTypes.bracketR)) {
        const isRest = this.eat(tokTypes.ellipsis)
        const isLabeled = this.tsLookAhead(() => {
          if (!this.tsIsIdentOrKeyword()) return false
          this.next()
          this.eat(tokTypes.question)
          return this.type === tokTypes.colon
        })
        if (isLabeled) {
          this.next()
          this.eat(tokTypes.question)
          this.expect(tokTypes.colon)
        }
        this.tsSkipType()
        if (!isRest) this.eat(tokTypes.question)
        if (!this.eat(tokTypes.comma)) {
          this.expect(tokTypes.bracketR)
          break
        }
      }
    }

    tsSkipObjectOrMappedType(): void {
      this.expect(tokTypes.braceL)
      // Mapped type: { [+|-]? readonly? [K in T (as U)?] [+|-]? ? : V ;? }
      const isMapped = this.tsLookAhead(() => {
        if (this.type === tokTypes.plusMin) this.next()
        if (this.isContextual("readonly")) this.next()
        if (!this.eat(tokTypes.bracketL)) return false
        if (!this.tsIsIdentOrKeyword()) return false
        this.next()
        return this.type === tokTypes._in
      })
      if (isMapped) {
        if (this.type === tokTypes.plusMin) this.next()
        if (this.isContextual("readonly")) this.next()
        this.expect(tokTypes.bracketL)
        this.next() // key name
        this.expect(tokTypes._in)
        this.tsSkipType()
        if (this.eatContextual("as")) this.tsSkipType()
        this.expect(tokTypes.bracketR)
        if (this.type === tokTypes.plusMin) this.next()
        this.eat(tokTypes.question)
        if (this.eat(tokTypes.colon)) this.tsSkipType()
        this.eat(tokTypes.semi) || this.eat(tokTypes.comma)
      } else {
        while (this.type !== tokTypes.braceR) {
          if (this.eat(tokTypes.semi) || this.eat(tokTypes.comma)) continue
          this.tsSkipTypeMember()
          this.eat(tokTypes.semi) || this.eat(tokTypes.comma)
        }
      }
      // A type never ends right before a regular expression: `x as () => { a: number } / 2` divides. A statement
      // starting with one after an interface still reads it, as parseExprAtom re-reads a `/` there.
      if (this.type !== tokTypes.braceR) this.unexpected()
      this.exprAllowed = false
      this.next()
    }

    tsSkipTypeMember(): void {
      // Call signature: <T>(...): R
      if (this.type === tokTypes.parenL || this.tsIsLt()) {
        if (this.tsIsLt()) this.tsSkipTypeParameters()
        this.tsSkipTypeParamListTuple()
        this.tsSkipReturnType()
        return
      }
      // Construct signature: new <T>(...): R
      if (this.type === tokTypes._new) {
        const isCtorSig = this.tsLookAhead(() => {
          this.next()
          return this.type === tokTypes.parenL || this.tsIsLt()
        })
        if (isCtorSig) {
          this.next()
          if (this.tsIsLt()) this.tsSkipTypeParameters()
          this.tsSkipTypeParamListTuple()
          this.tsSkipReturnType()
          return
        }
      }
      // readonly modifier and get / set accessor in type literal
      if (this.isContextual("readonly") && this.tsIsTypeMemberModifier()) this.next()
      if ((this.isContextual("get") || this.isContextual("set")) && this.tsIsTypeMemberModifier()) this.next()
      // Index signature [k: string]: V or computed property [expr]: V
      if (this.eat(tokTypes.bracketL)) {
        const isIndex = this.tsLookAhead(() => {
          if (!this.tsIsIdentOrKeyword()) return false
          this.next()
          return this.type === tokTypes.colon
        })
        if (isIndex) {
          this.next()
          this.expect(tokTypes.colon)
          this.tsSkipType()
          this.expect(tokTypes.bracketR)
          this.tsSkipTypeAnnotation()
          return
        }
        this.parseExpression()
        this.expect(tokTypes.bracketR)
      } else if (this.type === tokTypes.string || this.type === tokTypes.num || this.tsIsIdentOrKeyword()) {
        this.next()
      } else {
        this.unexpected()
      }
      this.eat(tokTypes.question)
      if (this.tsIsLt() || this.type === tokTypes.parenL) {
        if (this.tsIsLt()) this.tsSkipTypeParameters()
        this.tsSkipTypeParamListTuple()
        this.tsSkipReturnType()
      } else {
        this.tsSkipTypeAnnotation()
      }
    }

    tsIsTypeMemberModifier(): boolean {
      return this.tsLookAhead(() => {
        this.next()
        return (
          this.type !== tokTypes.colon &&
          this.type !== tokTypes.question &&
          this.type !== tokTypes.parenL &&
          this.type !== tokTypes.semi &&
          this.type !== tokTypes.comma &&
          this.type !== tokTypes.braceR &&
          !this.tsIsLt()
        )
      })
    }

    tsSkipTypeParameters(): void {
      if (!this.tsIsLt()) this.unexpected()
      this.next()
      if (this.tsIsGt()) this.unexpected() // empty <> is invalid in TS type parameters
      while (!this.tsEatGt()) {
        // Modifiers: const, in, out (in any valid combination: const, in, out, in out). In `<out extends T>`, `out`
        // is the parameter's name.
        while (
          (this.type === tokTypes._const || this.type === tokTypes._in || this.isContextual("out")) &&
          this.tsLookAhead(() => {
            this.next()
            return this.tsIsIdentOrKeyword() && this.type !== tokTypes._extends
          })
        ) {
          this.next()
        }
        if (!this.tsIsIdentOrKeyword()) this.unexpected()
        this.next()
        if (this.eat(tokTypes._extends)) this.tsSkipType()
        if (this.eat(tokTypes.eq)) this.tsSkipType()
        if (!this.eat(tokTypes.comma)) {
          this.tsExpectGt()
          break
        }
      }
    }

    tsSkipTypeArguments(): void {
      if (!this.tsIsLt()) this.unexpected()
      this.next()
      if (this.tsIsGt()) this.unexpected() // empty <> is invalid in TS type arguments
      while (!this.tsEatGt()) {
        this.tsSkipType()
        if (!this.eat(tokTypes.comma)) {
          this.tsExpectGt()
          break
        }
      }
    }

    /** Skips a bracketed token run starting with `open`, whose brackets must each close with their own kind. */
    tsSkipBalanced(open: TokenType): void {
      if (this.type !== open) this.unexpected()
      const closers: Array<TokenType> = []
      let afterExprStart = true
      do {
        const type = this.type
        // A postfix `!` is unambiguously a non-null assertion: a following `/` divides rather than starting a regexp.
        if (type === tokTypes.prefix && this.value === "!" && !afterExprStart && !this.tsHasLineBreakBefore()) {
          this.exprAllowed = false
        }
        afterExprStart = this.exprAllowed
        const close = CLOSING_BRACKETS.get(type)
        if (close !== undefined) closers.push(close)
        else if (type === tokTypes.eof) this.unexpected()
        else if (type === tokTypes.braceR || type === tokTypes.bracketR || type === tokTypes.parenR) {
          if (closers.pop() !== type) this.unexpected()
        }
        // `void` and `>` may end a TS type before division (`a as Box<T> / 2`, `a as void / 2`) or precede a real
        // regexp (`a > /}/ `, `void /[)]/`). Let Acorn lex normally first so real regexps keep their brackets intact,
        // and only fall back to division if Acorn throws a SyntaxError (unterminated regexp).
        const maybeTypeEnd =
          type === tokTypes._void ||
          ((type === tokTypes.relational || type === tokTypes.bitShift) && String(this.value).startsWith(">"))
        if (maybeTypeEnd) {
          const saved = this.tsSaveState()
          try {
            this.next()
          } catch (error) {
            if (!(error instanceof SyntaxError)) throw error
            this.tsRestoreState(saved)
            this.exprAllowed = false
            this.next()
          }
        } else {
          this.next()
        }
      } while (closers.length > 0)
    }

    // --- Statement Lists (skip erased TS declarations) ---

    // Scans only standalone string directives and erased TS declarations, so it never parses a JS expression or
    // enters a function body: the lookahead stays linear in the input size.
    tsScanLeadingUseStrict(topLevel: boolean): boolean {
      const previous = this.tsScanningStrictDirectives
      const prevParenArrow = this.tsParenArrow
      const prevArrowFailed = this.tsArrowFailed
      const prevFnTypeFailed = this.tsFnTypeFailed
      const prevInferFailed = this.tsInferFailed
      const prevTypeArgsFailed = this.tsTypeArgsFailed
      const prevExprTypeArgsFailed = this.tsExprTypeArgsFailed
      this.tsScanningStrictDirectives = true
      this.tsParenArrow = new Map()
      this.tsArrowFailed = new Set()
      this.tsFnTypeFailed = new Set()
      this.tsInferFailed = new Set()
      this.tsTypeArgsFailed = new Set()
      this.tsExprTypeArgsFailed = new Set()
      try {
        return this.tsScanLeadingUseStrictTokens(topLevel)
      } catch {
        return false
      } finally {
        this.tsScanningStrictDirectives = previous
        this.tsParenArrow = prevParenArrow
        this.tsArrowFailed = prevArrowFailed
        this.tsFnTypeFailed = prevFnTypeFailed
        this.tsInferFailed = prevInferFailed
        this.tsTypeArgsFailed = prevTypeArgsFailed
        this.tsExprTypeArgsFailed = prevExprTypeArgsFailed
      }
    }

    tsScanLeadingUseStrictTokens(topLevel: boolean): boolean {
      while (this.type !== tokTypes.eof && this.type !== tokTypes.braceR) {
        if (this.type === tokTypes.string) {
          const raw = this.input.slice(this.start + 1, this.end - 1)
          this.next()
          if (this.eat(tokTypes.semi)) {
            if (raw === "use strict") return true
            continue
          }
          if (this.type === tokTypes.eof || this.type === tokTypes.braceR) return raw === "use strict"
          if (!this.tsHasLineBreakBefore()) return false
          if (LINE_BREAK_EXPRESSION_CONTINUATIONS.has(this.type)) return false
          if (raw === "use strict") return true
          continue
        }
        if (this.type === tokTypes._function) {
          if (!this.tsSkipFunctionOverload()) return false
          continue
        }
        if (this.type === tokTypes.name && !this.containsEsc) {
          const word = String(this.value)
          if (word === "type" && this.tsIsTypeAliasDeclaration()) {
            this.tsSkipTypeAlias()
            continue
          }
          if (word === "interface" && this.tsIsInterfaceDeclaration()) {
            this.tsSkipInterface()
            continue
          }
          if (word === "declare" && this.tsIsDeclareStatement()) {
            this.tsSkipDeclare()
            continue
          }
          if ((word === "namespace" || word === "module") && this.tsIsNamespaceDeclaration()) {
            this.tsParseNamespace(this.tsInAmbient)
            continue
          }
          if (word === "async") {
            if (!this.tsSkipFunctionOverload()) return false
            continue
          }
        }
        if (this.type === tokTypes._import && topLevel) {
          if (!this.tsIsImportDeclaration()) return false
          const stmt = this.parseImport(this.startNode())
          if (stmt.type !== ERASED_STATEMENT) return false
          continue
        }
        if (this.type === tokTypes._export && topLevel) {
          if (!this.tsSkipErasedExport()) return false
          continue
        }
        return false
      }
      return false
    }

    tsSkipFunctionOverload(): boolean {
      if (this.isContextual("async")) {
        this.next()
        if (this.tsHasLineBreakBefore()) return false
      }
      if (this.type !== tokTypes._function) return false
      this.next()
      this.eat(tokTypes.star)
      if (this.type !== tokTypes.name) return false
      this.next()
      if (this.tsIsLt()) this.tsSkipTypeParameters()
      this.tsSkipBalanced(tokTypes.parenL)
      this.tsSkipReturnType()
      if (this.eat(tokTypes.semi)) return true
      return this.canInsertSemicolon() && this.type !== tokTypes.braceL
    }

    tsSkipErasedExport(): boolean {
      this.next() // export
      if (this.type === tokTypes._function) return this.tsSkipFunctionOverload()
      if (this.type === tokTypes.name && !this.containsEsc && this.value === "async") {
        return this.tsSkipFunctionOverload()
      }
      if (this.type === tokTypes._default) {
        const isDefaultInterface = this.tsLookAhead(() => {
          this.next()
          if (!this.isContextual("interface") || this.containsEsc) return false
          this.next()
          return this.type === tokTypes.name
        })
        if (!isDefaultInterface) return false
        this.next() // default
        this.tsSkipInterface()
        return true
      }
      if (this.type === tokTypes.name && !this.containsEsc) {
        if (this.value === "interface" && this.tsIsInterfaceDeclaration()) {
          this.tsSkipInterface()
          return true
        }
        if (this.value === "type") {
          if (this.tsIsTypeAliasDeclaration()) {
            this.tsSkipTypeAlias()
            return true
          }
          if (this.tsLookAhead(() => (this.next(), this.type === tokTypes.braceL || this.type === tokTypes.star))) {
            this.tsSkipExportType()
            return true
          }
          return false
        }
        if (this.value === "declare" && this.tsIsDeclareStatement()) {
          this.tsSkipDeclare()
          return true
        }
        if ((this.value === "namespace" || this.value === "module") && this.tsIsNamespaceDeclaration()) {
          this.tsParseNamespace(this.tsInAmbient)
          return true
        }
        if (
          this.value === "as" &&
          this.tsLookAhead(() => (this.next(), this.isContextual("namespace") && !this.containsEsc))
        ) {
          this.next() // as
          this.next() // namespace
          this.parseIdent()
          this.semicolon()
          return true
        }
        return false
      }
      if (this.type === tokTypes.braceL) {
        const named = this.tsParseExportTypeSpecifiers(this.startNode(), undefined)
        return named?.type === ERASED_STATEMENT
      }
      return false
    }

    tsRelexFirstTokenInStrictMode(): void {
      // parse() lexed the first token before strict mode was known here, so re-lex it from its own start with the
      // tokenizer state reset to what the constructor had before its first nextToken() call.
      this.curLine = this.startLoc.line
      this.lineStart = this.start - this.startLoc.column
      this.pos = this.start
      this.lastTokStart = this.lastTokEnd = this.start
      this.type = tokTypes.eof
      this.value = null
      this.containsEsc = false
      this.context = this.initialContext()
      this.exprAllowed = true
      this.nextToken()
    }

    override strictDirective(start: number): boolean {
      if (this.type === tokTypes.braceL && start === this.end) {
        const state = this.tsSaveState()
        let hasUseStrict = false
        try {
          this.next()
          hasUseStrict = this.tsScanLeadingUseStrict(false)
        } finally {
          this.tsRestoreState(state)
        }
        if (hasUseStrict) return true
      }
      return super.strictDirective(start)
    }

    override adaptDirectivePrologue(statements: Array<AnyNode>): void {
      // An expression unwrapped from `as`, `satisfies` or `!` is not a directive, and it ends any directive prologue.
      const wrapped = statements.findIndex(
        (s) => s.type === "ExpressionStatement" && s.expression?.[TS_WRAPPED] === true,
      )
      if (wrapped >= 0) {
        for (let i = wrapped; i < statements.length; i++) delete statements[i].directive
        super.adaptDirectivePrologue(statements.slice(0, wrapped))
      } else {
        super.adaptDirectivePrologue(statements)
      }
    }

    override parseTopLevel(node: AnyNode): AnyNode {
      if (!this.strict) {
        const state = this.tsSaveState()
        let hasUseStrict = false
        try {
          hasUseStrict = this.tsScanLeadingUseStrict(true)
        } finally {
          this.tsRestoreState(state)
        }
        if (hasUseStrict) {
          this.strict = true
          this.tsRelexFirstTokenInStrictMode()
        }
      }
      const program = super.parseTopLevel(node)
      program.body = program.body.filter((s: AnyNode) => s.type !== ERASED_STATEMENT)
      this.adaptDirectivePrologue(program.body)
      return program
    }

    override parseBlock(createNewLexicalScope = true, node?: AnyNode, exitStrict?: boolean): AnyNode {
      const block = super.parseBlock(createNewLexicalScope, node, exitStrict)
      block.body = block.body.filter((s: AnyNode) => s.type !== ERASED_STATEMENT)
      return block
    }

    override parseClassStaticBlock(node: AnyNode): AnyNode {
      const block = super.parseClassStaticBlock(node)
      block.body = block.body.filter((s: AnyNode) => s.type !== ERASED_STATEMENT)
      return block
    }

    override parseSwitchStatement(node: AnyNode): AnyNode {
      const sw = super.parseSwitchStatement(node)
      for (const c of sw.cases) c.consequent = c.consequent.filter((s: AnyNode) => s.type !== ERASED_STATEMENT)
      return sw
    }

    // --- Statements ---

    override parseStatement(context: string | null, topLevel?: boolean, exports?: Record<string, boolean>): AnyNode {
      // Decorators at statement position (`@dec class A {}`, `@dec export class A {}`)
      if (this.type === atTok) {
        this.tsUnsupported(TS_UNSUPPORTED.decorator)
      }

      // `const enum`
      if (this.type === tokTypes._const) {
        const isConstEnum = this.tsLookAhead(() => {
          this.next()
          return !this.tsHasLineBreakBefore() && this.isContextual("enum") && !this.containsEsc
        })
        if (isConstEnum) {
          if (this.tsInAmbient) {
            this.next()
            return this.tsSkipEnum()
          }
          this.tsUnsupported(TS_UNSUPPORTED.enum)
        }
      }

      // `enum`
      if (this.isContextual("enum") && !this.containsEsc) {
        if (this.tsInAmbient) return this.tsSkipEnum()
        this.tsUnsupported(TS_UNSUPPORTED.enum)
      }

      // Erased declarations can't stand in for a statement, and tsc only allows imports and exports at the top level.
      if (
        !topLevel &&
        (this.type === tokTypes._export || (this.type === tokTypes._import && this.tsIsImportDeclaration()))
      ) {
        this.raise(this.start, "'import' and 'export' may only appear at the top level")
      }

      if (this.type === tokTypes.name && !this.containsEsc) {
        const word = this.value
        if (word === "interface" && this.tsIsInterfaceDeclaration()) {
          if (context) this.unexpected()
          return this.tsSkipInterface()
        }
        if (word === "type" && this.tsIsTypeAliasDeclaration()) {
          if (context) this.unexpected()
          return this.tsSkipTypeAlias()
        }
        if (word === "declare" && this.tsIsDeclareStatement()) {
          if (context) this.unexpected()
          return this.tsSkipDeclare()
        }
        if (word === "abstract" && this.tsIsAbstractClass()) {
          if (context) this.unexpected()
          const node = this.startNode()
          this.next() // skip `abstract`
          return this.parseClass(node, true)
        }
        if ((word === "namespace" || word === "module") && this.tsIsNamespaceDeclaration()) {
          if (context) this.unexpected()
          return this.tsParseNamespace(this.tsInAmbient)
        }
      }

      return super.parseStatement(context, topLevel, exports)
    }

    tsIsImportDeclaration(): boolean {
      return this.tsLookAhead(() => {
        this.next()
        return this.type !== tokTypes.parenL && this.type !== tokTypes.dot
      })
    }

    tsIsInterfaceDeclaration(): boolean {
      return this.tsLookAhead(() => {
        this.next()
        if (this.tsHasLineBreakBefore() || this.type !== tokTypes.name) return false
        this.next()
        return this.type === tokTypes.braceL || this.type === tokTypes._extends || this.tsIsLt()
      })
    }

    tsSkipInterface(): AnyNode {
      this.next() // interface
      this.next() // name
      if (this.tsIsLt()) this.tsSkipTypeParameters()
      if (this.eat(tokTypes._extends)) {
        do {
          this.tsSkipQualifiedName()
          if (this.tsIsLt()) this.tsSkipTypeArguments()
        } while (this.eat(tokTypes.comma))
      }
      this.tsSkipObjectOrMappedType()
      return this.tsErased()
    }

    tsIsTypeAliasDeclaration(): boolean {
      return this.tsLookAhead(() => {
        this.next()
        if (this.tsHasLineBreakBefore() || this.type !== tokTypes.name) return false
        this.next()
        return this.type === tokTypes.eq || this.tsIsLt()
      })
    }

    tsSkipTypeAlias(): AnyNode {
      this.next() // type
      this.next() // name
      if (this.tsIsLt()) this.tsSkipTypeParameters()
      this.expect(tokTypes.eq)
      this.tsSkipType()
      this.semicolon()
      return this.tsErased()
    }

    tsIsDeclareStatement(): boolean {
      return this.tsLookAhead(() => {
        this.next()
        if (this.tsHasLineBreakBefore()) return false
        const name = this.type === tokTypes.name ? String(this.value) : this.type.keyword
        if (name === undefined || !TYPE_DECLARATION_STARTERS.has(name)) return false
        if (name === "async") {
          this.next()
          return !this.tsHasLineBreakBefore() && this.type === tokTypes._function
        }
        if (name === "abstract") {
          this.next()
          return !this.tsHasLineBreakBefore() && this.type === tokTypes._class
        }
        if (name === "global") {
          this.next()
          return this.type === tokTypes.braceL
        }
        return true
      })
    }

    tsSkipDeclare(): AnyNode {
      this.next() // declare
      const prevAmbient = this.tsInAmbient
      this.tsInAmbient = true
      try {
        if (this.type === tokTypes._const) {
          if (
            this.tsLookAhead(() => {
              this.next()
              return !this.tsHasLineBreakBefore() && this.isContextual("enum") && !this.containsEsc
            })
          ) {
            this.next()
            return this.tsSkipEnum()
          }
          return this.tsSkipAmbientVar()
        }
        if (this.type === tokTypes._var || this.isContextual("let")) return this.tsSkipAmbientVar()
        if (this.isContextual("enum") && !this.containsEsc) return this.tsSkipEnum()
        if (this.type === tokTypes._function) return this.tsSkipAmbientFunction()
        if (this.isContextual("async")) {
          this.next()
          return this.tsSkipAmbientFunction()
        }
        if (this.isContextual("abstract")) {
          this.next()
          return this.tsSkipAmbientClass()
        }
        if (this.type === tokTypes._class) return this.tsSkipAmbientClass()
        if (this.isContextual("interface")) return this.tsSkipInterface()
        if (this.isContextual("type")) return this.tsSkipTypeAlias()
        if (this.isContextual("global")) {
          this.next()
          this.tsSkipBalanced(tokTypes.braceL)
          return this.tsErased()
        }
        if (this.isContextual("namespace") || this.isContextual("module")) {
          return this.tsParseNamespace(true)
        }
        this.unexpected()
      } finally {
        this.tsInAmbient = prevAmbient
      }
    }

    tsSkipAmbientVar(): AnyNode {
      this.next() // const/let/var
      do {
        this.tsSkipAmbientPattern()
        if (this.type === tokTypes.prefix && this.value === "!") this.next()
        this.tsSkipTypeAnnotation()
        if (this.eat(tokTypes.eq)) this.parseMaybeAssign()
      } while (this.eat(tokTypes.comma))
      this.semicolon()
      return this.tsErased()
    }

    tsSkipAmbientPattern(): void {
      if (this.type === tokTypes.braceL || this.type === tokTypes.bracketL) {
        this.tsSkipBalanced(this.type)
        return
      }
      if (!this.tsIsIdentOrKeyword()) this.unexpected()
      this.next()
    }

    tsSkipAmbientFunction(): AnyNode {
      this.expect(tokTypes._function)
      this.eat(tokTypes.star)
      if (this.tsIsIdentOrKeyword()) this.next()
      if (this.tsIsLt()) this.tsSkipTypeParameters()
      this.tsSkipAmbientParams()
      this.tsSkipReturnType()
      this.semicolon()
      return this.tsErased()
    }

    tsSkipAmbientParams(): void {
      this.expect(tokTypes.parenL)
      while (this.type !== tokTypes.parenR) {
        if (this.eat(tokTypes.ellipsis)) {
          this.tsSkipAmbientPattern()
          this.tsSkipTypeAnnotation()
          this.eat(tokTypes.comma)
          break
        }
        // Skip modifiers in ambient constructor signatures
        while (this.type === tokTypes.name && PARAM_MODIFIERS.has(String(this.value))) {
          const isMod = this.tsLookAhead(() => {
            this.next()
            return this.type !== tokTypes.colon && this.type !== tokTypes.question && this.type !== tokTypes.comma && this.type !== tokTypes.parenR && this.type !== tokTypes.eq
          })
          if (!isMod) break
          this.next()
        }
        this.tsSkipAmbientPattern()
        this.eat(tokTypes.question)
        this.tsSkipTypeAnnotation()
        if (this.eat(tokTypes.eq)) this.parseMaybeAssign()
        if (!this.eat(tokTypes.comma)) break
      }
      this.expect(tokTypes.parenR)
    }

    tsSkipAmbientClass(): AnyNode {
      this.expect(tokTypes._class)
      if (this.tsIsIdentOrKeyword()) this.next()
      if (this.tsIsLt()) this.tsSkipTypeParameters()
      if (this.eat(tokTypes._extends)) {
        this.parseExprSubscripts(null, false)
        if (this.tsIsLt()) this.tsSkipTypeArguments()
      }
      if (this.eatContextual("implements")) {
        do {
          this.tsSkipQualifiedName()
          if (this.tsIsLt()) this.tsSkipTypeArguments()
        } while (this.eat(tokTypes.comma))
      }
      this.tsSkipBalanced(tokTypes.braceL)
      return this.tsErased()
    }

    tsSkipEnum(): AnyNode {
      this.expectContextual("enum")
      if (!this.tsIsIdentOrKeyword()) this.unexpected()
      this.next()
      this.tsSkipBalanced(tokTypes.braceL)
      return this.tsErased()
    }

    tsIsAbstractClass(): boolean {
      return this.tsLookAhead(() => {
        this.next()
        return !this.tsHasLineBreakBefore() && this.type === tokTypes._class
      })
    }

    tsIsNamespaceDeclaration(): boolean {
      return this.tsLookAhead(() => {
        const kw = this.value
        this.next()
        if (this.tsHasLineBreakBefore()) return false
        if (kw === "module" && this.type === tokTypes.string) {
          this.next()
          return this.type === tokTypes.braceL || this.type === tokTypes.semi || this.canInsertSemicolon()
        }
        if (this.type !== tokTypes.name) return false
        this.next()
        while (this.eat(tokTypes.dot)) {
          if (!this.tsIsIdentOrKeyword()) return false
          this.next()
        }
        return this.type === tokTypes.braceL
      })
    }

    tsParseNamespace(ambient: boolean): AnyNode {
      const startLoc = this.startLoc
      this.next() // namespace / module
      if (this.type === tokTypes.string) {
        // Ambient module `declare module "foo" { ... }` or `declare module "foo";`
        if (!ambient) this.tsUnsupported(TS_UNSUPPORTED.namespace, startLoc)
        this.next()
        if (this.type === tokTypes.braceL) {
          this.tsSkipBalanced(tokTypes.braceL)
        } else {
          this.semicolon()
        }
        return this.tsErased()
      }
      this.tsSkipQualifiedName()
      if (ambient) {
        this.tsSkipBalanced(tokTypes.braceL)
        return this.tsErased()
      }
      // Non-ambient namespace: allowed only if every statement in its body is type-only (no runtime values).
      this.expect(tokTypes.braceL)
      while (!this.eat(tokTypes.braceR)) {
        if (!this.tsSkipTypeOnlyNamespaceMember(false)) {
          this.tsUnsupported(TS_UNSUPPORTED.namespace, startLoc)
        }
      }
      return this.tsErased()
    }

    tsSkipTypeOnlyNamespaceMember(ambient: boolean): boolean {
      if (this.type === tokTypes._import) {
        const isImportType = this.tsLookAhead(() => {
          this.next()
          return this.isContextual("type") && !this.containsEsc
        })
        if (!isImportType) return false
        const stmt = this.parseImport(this.startNode())
        return stmt.type === ERASED_STATEMENT
      }
      this.eat(tokTypes._export)
      if (ambient && this.type === tokTypes._const) {
        const isConstEnum = this.tsLookAhead(() => {
          this.next()
          return !this.tsHasLineBreakBefore() && this.isContextual("enum") && !this.containsEsc
        })
        if (isConstEnum) {
          this.next() // const
          this.tsSkipEnum()
          return true
        }
      }
      if (this.type !== tokTypes.name || this.containsEsc) return false
      if (this.value === "interface" && this.tsIsInterfaceDeclaration()) {
        this.tsSkipInterface()
        return true
      }
      if (this.value === "type" && this.tsIsTypeAliasDeclaration()) {
        this.tsSkipTypeAlias()
        return true
      }
      if (this.value === "declare" && this.tsIsDeclareStatement()) {
        return this.tsSkipTypeOnlyNamespaceDeclare()
      }
      // A nested namespace is type-only when all of its members are.
      if ((this.value === "namespace" || this.value === "module") && this.tsIsNamespaceDeclaration()) {
        return this.tsTryTypeOnlyNestedNamespace(ambient)
      }
      return false
    }

    tsSkipTypeOnlyNamespaceDeclare(): boolean {
      this.next() // declare
      if (this.type === tokTypes._const) {
        const isConstEnum = this.tsLookAhead(() => {
          this.next()
          return !this.tsHasLineBreakBefore() && this.isContextual("enum") && !this.containsEsc
        })
        if (!isConstEnum) return false
        this.next() // const
        this.tsSkipEnum()
        return true
      }
      if (this.isContextual("type")) {
        this.tsSkipTypeAlias()
        return true
      }
      if (this.isContextual("interface")) {
        this.tsSkipInterface()
        return true
      }
      if (this.isContextual("namespace") || this.isContextual("module")) {
        if (!this.tsIsNamespaceDeclaration()) return false
        return this.tsTryTypeOnlyNestedNamespace(true)
      }
      if (this.isContextual("global")) {
        this.next()
        if (this.type !== tokTypes.braceL) return false
        return this.tsSkipTypeOnlyNestedNamespaceBody(true)
      }
      return false
    }

    tsTryTypeOnlyNestedNamespace(ambient: boolean): boolean {
      this.next() // namespace / module
      if (this.type === tokTypes.string) {
        if (!ambient) return false
        this.next()
        if (this.type !== tokTypes.braceL) return false
        return this.tsSkipTypeOnlyNestedNamespaceBody(ambient)
      }
      this.tsSkipQualifiedName()
      if (this.type !== tokTypes.braceL) return false
      return this.tsSkipTypeOnlyNestedNamespaceBody(ambient)
    }

    tsSkipTypeOnlyNestedNamespaceBody(ambient: boolean): boolean {
      this.expect(tokTypes.braceL)
      while (!this.eat(tokTypes.braceR)) {
        if (!this.tsSkipTypeOnlyNamespaceMember(ambient)) return false
      }
      return true
    }

    // --- Imports & Exports ---

    override parseImport(node: AnyNode): AnyNode {
      const startLoc = this.startLoc
      this.next() // import

      // `import "mod"`
      if (this.type === tokTypes.string) {
        node.specifiers = []
        node.source = this.parseExprAtom()
        node.attributes = this.parseWithClause()
        this.semicolon()
        return this.finishNode(node, "ImportDeclaration")
      }

      // `import type ...`
      if (this.isContextual("type") && !this.containsEsc) {
        const kind = this.tsLookAhead(() => {
          this.next()
          if (this.type === tokTypes.eq) return "default-eq"
          if (this.type === tokTypes.name && this.value === "from") {
            // `import type from "m"` imports a default named `type`; `import type from from "m"` a type named `from`.
            this.next()
            return this.isContextual("from") ? "import-type" : "default-named-type"
          }
          if (this.type === tokTypes.comma) return "default-named-type"
          if (this.type === tokTypes.braceL || this.type === tokTypes.star) return "import-type"
          if (this.type === tokTypes.name) {
            this.next()
            if (this.type === tokTypes.eq) return "import-type-eq"
            return "import-type"
          }
          return "default-named-type"
        })
        if (kind === "import-type-eq") {
          this.tsUnsupported(TS_UNSUPPORTED.importEquals, startLoc)
        }
        if (kind === "import-type") {
          this.next() // consume `type`
          this.tsSkipTypeOnlyImportSpecifiers()
          this.expectContextual("from")
          if (this.type !== tokTypes.string) this.unexpected()
          this.next()
          this.parseWithClause()
          this.semicolon()
          return this.tsErased()
        }
      }

      // `import x = require("...")` or `import x = A.B`
      if (this.type === tokTypes.name) {
        const isImportEquals = this.tsLookAhead(() => {
          this.next()
          return this.type === tokTypes.eq
        })
        if (isImportEquals) {
          this.tsUnsupported(TS_UNSUPPORTED.importEquals, startLoc)
        }
      }

      let hadTypeSpecifier = false
      const specifiers: Array<AnyNode> = []
      if (this.type === tokTypes.name) {
        specifiers.push(this.parseImportDefaultSpecifier())
        if (this.eat(tokTypes.comma)) {
          if (this.type === tokTypes.star) {
            specifiers.push(this.parseImportNamespaceSpecifier())
          } else {
            hadTypeSpecifier = this.tsParseNamedImportSpecifiers(specifiers)
          }
        }
      } else if (this.type === tokTypes.star) {
        specifiers.push(this.parseImportNamespaceSpecifier())
      } else {
        hadTypeSpecifier = this.tsParseNamedImportSpecifiers(specifiers)
      }

      this.expectContextual("from")
      node.source = this.type === tokTypes.string ? this.parseExprAtom() : this.unexpected()
      node.attributes = this.parseWithClause()
      this.semicolon()

      // `import { type Foo } from "mod"`: all specifiers were type-only, so erase the whole import.
      if (hadTypeSpecifier && specifiers.length === 0) return this.tsErased()

      node.specifiers = specifiers
      return this.finishNode(node, "ImportDeclaration")
    }

    tsSkipTypeOnlyImportSpecifiers(): void {
      if (this.type === tokTypes.name) {
        this.next()
        if (!this.eat(tokTypes.comma)) return
      }
      if (this.eat(tokTypes.star)) {
        this.expectContextual("as")
        this.parseIdent()
        return
      }
      this.expect(tokTypes.braceL)
      while (!this.eat(tokTypes.braceR)) {
        this.parseModuleExportName()
        if (this.eatContextual("as")) this.parseIdent()
        if (!this.eat(tokTypes.comma)) {
          this.expect(tokTypes.braceR)
          break
        }
      }
    }

    // Inline `type Foo` or `type Foo as Bar`, resolved the way tsc does around a name `as`: `{ type }`, `{ type as x }`
    // and `{ type as as }` name the value `type`, while `{ type as }` and `{ type as as x }` name the type `as`.
    tsIsTypeSpecifier(): boolean {
      return (
        this.isContextual("type") &&
        !this.containsEsc &&
        this.tsLookAhead(() => {
          this.next()
          if (this.type === tokTypes.comma || this.type === tokTypes.braceR) return false
          if (this.isContextual("as") && !this.containsEsc) {
            this.next()
            if (this.type === tokTypes.comma || this.type === tokTypes.braceR) return true
            if (!this.isContextual("as") || this.containsEsc) return false
            this.next()
            return this.tsIsIdentOrKeyword() || this.type === tokTypes.string
          }
          return true
        })
      )
    }

    tsParseNamedImportSpecifiers(out: Array<AnyNode>): boolean {
      let hadType = false
      this.expect(tokTypes.braceL)
      let first = true
      while (!this.eat(tokTypes.braceR)) {
        if (!first) {
          this.expect(tokTypes.comma)
          if (this.afterTrailingComma(tokTypes.braceR)) break
        } else {
          first = false
        }
        if (this.tsIsTypeSpecifier()) {
          hadType = true
          this.next() // skip `type`
          this.parseModuleExportName()
          if (this.eatContextual("as")) this.parseIdent()
        } else {
          out.push(this.parseImportSpecifier())
        }
      }
      return hadType
    }

    override shouldParseExportStatement(): boolean {
      return (
        (this.isContextual("abstract") && !this.containsEsc && this.tsIsAbstractClass()) ||
        super.shouldParseExportStatement()
      )
    }

    override parseExport(node: AnyNode, exports?: Record<string, boolean>): AnyNode {
      const startLoc = this.startLoc
      // Read TypeScript forms past `export` directly, and hand everything else back to Acorn from `export`.
      const saved = this.tsSaveState()
      this.next()
      if (this.type === tokTypes.eq) this.tsUnsupported(TS_UNSUPPORTED.exportAssignment, startLoc)
      if (this.type === atTok) this.tsUnsupported(TS_UNSUPPORTED.decorator)
      if (this.type === tokTypes._default) {
        const isDefaultInterface = this.tsLookAhead(() => {
          this.next()
          if (!this.isContextual("interface") || this.containsEsc) return false
          this.next()
          return this.type === tokTypes.name
        })
        if (isDefaultInterface) {
          this.next() // default
          return this.tsSkipInterface()
        }
      }
      if (this.type === tokTypes._import) {
        const isImportEquals = this.tsLookAhead(() => {
          this.next()
          if (this.type !== tokTypes.name) return false
          const maybeType = this.isContextual("type") && !this.containsEsc
          this.next()
          if (this.type === tokTypes.eq) return true
          if (!maybeType || this.type !== tokTypes.name) return false
          this.next()
          return this.type === tokTypes.eq
        })
        if (isImportEquals) this.tsUnsupported(TS_UNSUPPORTED.importEquals, startLoc)
      }
      if (this.isContextual("enum") && !this.containsEsc) this.tsUnsupported(TS_UNSUPPORTED.enum)
      if (
        this.type === tokTypes._const &&
        this.tsLookAhead(() => {
          this.next()
          return !this.tsHasLineBreakBefore() && this.isContextual("enum") && !this.containsEsc
        })
      ) {
        this.tsUnsupported(TS_UNSUPPORTED.enum)
      }
      if (this.type === tokTypes._function || this.isAsyncFunction()) {
        // Erase `export [async] function f(...): R;` overloads instead of letting Acorn read `declaration.id`.
        const decl = this.parseStatement(null)
        if (decl.type === ERASED_STATEMENT) return decl
      } else if (this.type === tokTypes.name && !this.containsEsc) {
        if (this.value === "interface" && this.tsIsInterfaceDeclaration()) return this.tsSkipInterface()
        if (this.value === "type") {
          if (this.tsIsTypeAliasDeclaration()) return this.tsSkipTypeAlias()
          if (this.tsLookAhead(() => (this.next(), this.type === tokTypes.braceL || this.type === tokTypes.star))) {
            return this.tsSkipExportType()
          }
        }
        if (this.value === "declare" && this.tsIsDeclareStatement()) return this.tsSkipDeclare()
        if ((this.value === "namespace" || this.value === "module") && this.tsIsNamespaceDeclaration()) {
          return this.tsParseNamespace(this.tsInAmbient)
        }
        // `export as namespace Foo`
        if (this.value === "as" && this.tsLookAhead(() => (this.next(), this.isContextual("namespace") && !this.containsEsc))) {
          this.next() // as
          this.next() // namespace
          this.parseIdent()
          this.semicolon()
          return this.tsErased()
        }
      } else if (this.type === tokTypes.braceL) {
        const named = this.tsParseExportTypeSpecifiers(node, exports)
        if (named !== undefined) return named
      }
      this.tsRestoreState(saved)
      return super.parseExport(node, exports)
    }

    // `export { type A, B } [from ...]` with a type specifier: erased when every specifier is a type, else the value
    // specifiers' ExportNamedDeclaration. Undefined without type specifiers, which Acorn then parses.
    tsParseExportTypeSpecifiers(node: AnyNode, exports?: Record<string, boolean>): AnyNode | undefined {
      const specifiers: Array<AnyNode> = []
      let hadType = false
      this.expect(tokTypes.braceL)
      let first = true
      while (!this.eat(tokTypes.braceR)) {
        if (!first) {
          this.expect(tokTypes.comma)
          if (this.afterTrailingComma(tokTypes.braceR)) break
        } else {
          first = false
        }
        if (this.tsIsTypeSpecifier()) {
          hadType = true
          this.next()
          this.parseModuleExportName()
          if (this.eatContextual("as")) this.parseModuleExportName()
        } else {
          // Not registered in `exports` yet: without a type specifier this list is parsed again by Acorn.
          specifiers.push(this.parseExportSpecifier())
        }
      }
      if (!hadType) return undefined
      if (specifiers.length === 0) {
        if (this.eatContextual("from")) {
          if (this.type !== tokTypes.string) this.unexpected()
          this.next()
          this.parseWithClause()
        }
        this.semicolon()
        return this.tsErased()
      }
      for (const spec of specifiers) this.checkExport(exports, spec.exported, spec.exported.start)
      node.declaration = null
      node.specifiers = specifiers
      if (this.eatContextual("from")) {
        if (this.type !== tokTypes.string) this.unexpected()
        node.source = this.parseExprAtom()
        node.attributes = this.parseWithClause()
      } else {
        for (const spec of specifiers) {
          this.checkUnreserved(spec.local)
          this.checkLocalExport(spec.local)
          if (spec.local.type === "Literal") {
            this.raise(spec.local.start, "A string literal cannot be used as an exported binding without `from`.")
          }
        }
        node.source = null
        node.attributes = []
      }
      this.semicolon()
      return this.finishNode(node, "ExportNamedDeclaration")
    }

    tsSkipExportType(): AnyNode {
      this.next() // type
      if (this.eat(tokTypes.star)) {
        if (this.eatContextual("as")) this.parseModuleExportName()
        this.expectContextual("from")
        if (this.type !== tokTypes.string) this.unexpected()
        this.next()
        this.parseWithClause()
        this.semicolon()
        return this.tsErased()
      }
      this.expect(tokTypes.braceL)
      let first = true
      while (!this.eat(tokTypes.braceR)) {
        if (!first) {
          this.expect(tokTypes.comma)
          if (this.afterTrailingComma(tokTypes.braceR)) break
        } else {
          first = false
        }
        this.parseModuleExportName()
        if (this.eatContextual("as")) this.parseModuleExportName()
      }
      if (this.eatContextual("from")) {
        if (this.type !== tokTypes.string) this.unexpected()
        this.next()
        this.parseWithClause()
      }
      this.semicolon()
      return this.tsErased()
    }

    // --- Variables, Catch, Functions, Methods ---

    override parseVarId(decl: AnyNode, kind: string): void {
      super.parseVarId(decl, kind)
      // Definite assignment assertion `let x!: number`
      if (
        decl.id.type === "Identifier" &&
        this.type === tokTypes.prefix &&
        this.value === "!" &&
        !this.tsHasLineBreakBefore()
      ) {
        this.next()
      }
      this.tsSkipTypeAnnotation()
    }

    override parseCatchClauseParam(): AnyNode {
      const param = this.parseBindingAtom()
      this.tsSkipTypeAnnotation()
      const simple = param.type === "Identifier"
      this.enterScope(simple ? SCOPE_SIMPLE_CATCH : 0)
      this.checkLValPattern(param, simple ? BIND_SIMPLE_CATCH : BIND_LEXICAL)
      this.expect(tokTypes.parenR)
      return param
    }

    override parseFunctionBody(node: AnyNode, isArrowFunction?: boolean, isMethod?: boolean, forInit?: boolean): void {
      if (this.tsScanningStrictDirectives && this.type === tokTypes.braceL) {
        // Erased declarations parsed during a strict-directive scan (for example an ambient initializer) may hold
        // function expressions, whose bodies the lookahead does not need; skip the block tokens instead of parsing.
        const bodyStart = this.start
        const bodyStartLoc = this.startLoc
        this.tsSkipBalanced(tokTypes.braceL)
        node.body = this.startNodeAt(bodyStart, bodyStartLoc)
        node.body.body = []
        this.finishNode(node.body, "BlockStatement")
        node.expression = false
        this.exitScope()
        return
      }
      super.parseFunctionBody(node, isArrowFunction, isMethod, forInit)
    }

    override parseFunction(
      node: AnyNode,
      statement: number,
      allowExpressionBody?: boolean,
      isAsync?: boolean,
      forInit?: boolean,
    ): AnyNode {
      this.initFunction(node)
      if (this.type === tokTypes.star && (statement & FUNC_HANGING_STATEMENT)) this.unexpected()
      node.generator = this.eat(tokTypes.star)
      node.async = !!isAsync

      if (statement & FUNC_STATEMENT) {
        node.id = (statement & FUNC_NULLABLE_ID) && this.type !== tokTypes.name ? null : this.parseIdent()
      }

      const oldYieldPos = this.yieldPos
      const oldAwaitPos = this.awaitPos
      const oldAwaitIdentPos = this.awaitIdentPos
      this.yieldPos = 0
      this.awaitPos = 0
      this.awaitIdentPos = 0
      this.enterScope(functionFlags(node.async, node.generator))

      if (!(statement & FUNC_STATEMENT)) {
        node.id = this.type === tokTypes.name ? this.parseIdent() : null
      }

      if (this.tsIsLt()) this.tsSkipTypeParameters()
      this.parseFunctionParams(node)
      this.tsSkipReturnType()

      // Function overload signature (no body): `function f(x: number): number;` (not allowed in single-statement bodies).
      if ((statement & FUNC_STATEMENT) && !(statement & FUNC_HANGING_STATEMENT) && this.type !== tokTypes.braceL) {
        this.semicolon()
        this.exitScope()
        this.yieldPos = oldYieldPos
        this.awaitPos = oldAwaitPos
        this.awaitIdentPos = oldAwaitIdentPos
        return this.tsErased()
      }

      // Register the function declaration's name in the enclosing scope only once we know it has a body.
      if ((statement & FUNC_STATEMENT) && node.id && !(statement & FUNC_HANGING_STATEMENT)) {
        const fnScope = this.scopeStack.pop()!
        this.checkLValSimple(
          node.id,
          this.strict || node.generator || node.async
            ? this.treatFunctionsAsVar
              ? BIND_VAR
              : BIND_LEXICAL
            : BIND_FUNCTION,
        )
        this.scopeStack.push(fnScope)
      }

      this.parseFunctionBody(node, allowExpressionBody, false, forInit)

      this.yieldPos = oldYieldPos
      this.awaitPos = oldAwaitPos
      this.awaitIdentPos = oldAwaitIdentPos
      return this.finishNode(node, (statement & FUNC_STATEMENT) ? "FunctionDeclaration" : "FunctionExpression")
    }

    override parseFunctionParams(node: AnyNode): void {
      this.expect(tokTypes.parenL)
      node.params = this.tsParseParamList(false)
      this.checkYieldAwaitInDefaultParams()
    }

    tsParseParamList(inConstructor: boolean): Array<AnyNode> {
      const elts: Array<AnyNode> = []
      for (let index = 0; !this.eat(tokTypes.parenR); index++) {
        if (index > 0) this.expect(tokTypes.comma)
        if (this.afterTrailingComma(tokTypes.parenR)) break
        // Parameter decorator
        if (this.type === atTok) this.tsUnsupported(TS_UNSUPPORTED.decorator)
        // Explicit `this` parameter (first parameter only): erased completely.
        if (index === 0 && this.type === tokTypes._this) {
          this.next()
          this.eat(tokTypes.question)
          this.tsSkipTypeAnnotation()
          continue
        }
        // Constructor parameter property modifiers (`public`, `private`, `protected`, `readonly`, `override`)
        if (inConstructor && this.type === tokTypes.name && !this.containsEsc && PARAM_MODIFIERS.has(String(this.value))) {
          const isParamProp = this.tsLookAhead(() => {
            this.next()
            return (
              this.type !== tokTypes.colon &&
              this.type !== tokTypes.question &&
              this.type !== tokTypes.comma &&
              this.type !== tokTypes.parenR &&
              this.type !== tokTypes.eq
            )
          })
          if (isParamProp) this.tsUnsupported(TS_UNSUPPORTED.parameterProperty)
        }
        if (this.type === tokTypes.ellipsis) {
          const rest = this.parseRestBinding()
          this.eat(tokTypes.question)
          this.tsSkipTypeAnnotation()
          this.parseBindingListItem(rest)
          elts.push(rest)
          if (this.type === tokTypes.comma) {
            this.raiseRecoverable(this.start, "Comma is not permitted after the rest element")
          }
          this.expect(tokTypes.parenR)
          break
        }
        const startPos = this.start
        const startLoc = this.startLoc
        const atom = this.parseBindingAtom()
        this.eat(tokTypes.question)
        this.tsSkipTypeAnnotation()
        const elem = this.parseMaybeDefault(startPos, startLoc, atom)
        this.parseBindingListItem(elem)
        elts.push(elem)
      }
      return elts
    }

    override parseMethod(isGenerator: boolean, isAsync: boolean, allowDirectSuper?: boolean): AnyNode {
      // Read for this method only: methods and functions in its parameter defaults are neither signatures nor
      // constructors.
      const signature = this.tsMethodSignature
      const inConstructor = this.tsInConstructorParams
      this.tsMethodSignature = "none"
      this.tsInConstructorParams = false
      const node = this.startNode()
      const oldYieldPos = this.yieldPos
      const oldAwaitPos = this.awaitPos
      const oldAwaitIdentPos = this.awaitIdentPos

      this.initFunction(node)
      node.generator = isGenerator
      node.async = !!isAsync

      this.yieldPos = 0
      this.awaitPos = 0
      this.awaitIdentPos = 0
      this.enterScope(
        functionFlags(isAsync, node.generator) | SCOPE_SUPER | (allowDirectSuper ? SCOPE_DIRECT_SUPER : 0),
      )

      if (this.tsIsLt()) this.tsSkipTypeParameters()
      this.expect(tokTypes.parenL)
      node.params = this.tsParseParamList(inConstructor)
      this.checkYieldAwaitInDefaultParams()
      this.tsSkipReturnType()
      if (signature === "required" || (signature === "allowed" && this.type !== tokTypes.braceL)) {
        this.exitScope()
        node[SIGNATURE] = true
      } else {
        this.parseFunctionBody(node, false, true, false)
      }

      this.yieldPos = oldYieldPos
      this.awaitPos = oldAwaitPos
      this.awaitIdentPos = oldAwaitIdentPos
      return this.finishNode(node, "FunctionExpression")
    }

    override parsePropertyValue(
      prop: AnyNode,
      isPattern: boolean,
      isGenerator: boolean,
      isAsync: boolean,
      startPos: number,
      startLoc: Position,
      refDestructuringErrors: AnyNode,
      containsEsc: boolean,
    ): void {
      // Generic method in object literal: `{ m<T>(x: T): T { return x } }`
      if (!isPattern && this.tsIsLt()) {
        prop.method = true
        prop.value = this.parseMethod(isGenerator, isAsync)
        prop.kind = "init"
        return
      }
      super.parsePropertyValue(prop, isPattern, isGenerator, isAsync, startPos, startLoc, refDestructuringErrors, containsEsc)
    }

    // --- Classes ---

    override parseClassId(node: AnyNode, isStatement: boolean | string): void {
      super.parseClassId(node, isStatement)
      if (this.tsIsLt()) this.tsSkipTypeParameters()
    }

    override parseClassSuper(node: AnyNode): void {
      if (this.eat(tokTypes._extends)) {
        node.superClass = this.parseExprSubscripts(null, false)
        if (this.tsIsLt()) this.tsSkipTypeArguments()
      } else {
        node.superClass = null
      }
      if (this.eatContextual("implements")) {
        do {
          this.tsSkipQualifiedName()
          if (this.tsIsLt()) this.tsSkipTypeArguments()
        } while (this.eat(tokTypes.comma))
      }
    }

    override parseClassElement(constructorAllowsSuper: boolean): AnyNode | null {
      if (this.eat(tokTypes.semi)) return null

      // Decorator on a class element
      if (this.type === atTok) {
        this.tsUnsupported(TS_UNSUPPORTED.decorator)
      }

      const node = this.startNode()
      let keyName = ""
      let isGenerator = false
      let isAsync = false
      let kind = "method"
      let isStatic = false
      let isAbstract = false
      let isDeclare = false

      // Parse leading TS & JS class member modifiers in any valid order
      // (public, private, protected, readonly, override, abstract, declare, static).
      while (this.type === tokTypes.name && !this.containsEsc && CLASS_MODIFIERS.has(String(this.value))) {
        const word = String(this.value)
        if (word === "static" && isStatic) break
        if (word === "static" && this.tsLookAhead(() => (this.next(), this.type === tokTypes.braceL))) {
          this.next() // static
          this.next() // {
          this.parseClassStaticBlock(node)
          return node
        }
        const disallowNewline =
          word === "public" ||
          word === "private" ||
          word === "protected" ||
          word === "readonly" ||
          word === "abstract" ||
          word === "declare" ||
          word === "override"
        const isMod = this.tsLookAhead(() => {
          this.next()
          if (disallowNewline && this.tsHasLineBreakBefore()) return false
          return (
            !isMemberNameFollowNotModifier(this.type, this.value) &&
            (this.isClassElementNameStart() || this.type === tokTypes.star)
          )
        })
        if (!isMod) break
        if (word === "static") isStatic = true
        if (word === "abstract") isAbstract = true
        if (word === "declare") isDeclare = true
        this.next()
      }

      // Index signature: `[key: string]: unknown;`
      if (this.type === tokTypes.bracketL) {
        const isIndexSig = this.tsLookAhead(() => {
          this.next()
          if (!this.tsIsIdentOrKeyword()) return false
          this.next()
          return this.type === tokTypes.colon
        })
        if (isIndexSig) {
          this.next() // [
          this.next() // key
          this.expect(tokTypes.colon)
          this.tsSkipType()
          this.expect(tokTypes.bracketR)
          this.tsSkipTypeAnnotation()
          this.semicolon()
          return null
        }
      }

      node.static = isStatic

      if (this.eatContextual("async")) {
        if ((this.isClassElementNameStart() || this.type === tokTypes.star) && !this.canInsertSemicolon()) {
          isAsync = true
        } else {
          keyName = "async"
        }
      }
      if (!keyName && this.eat(tokTypes.star)) {
        isGenerator = true
      }
      if (!keyName && !isAsync && !isGenerator) {
        const lastValue = String(this.value)
        if (this.eatContextual("get") || this.eatContextual("set")) {
          if (
            !isMemberNameFollowNotModifier(this.type, this.value) &&
            this.isClassElementNameStart()
          ) {
            kind = lastValue
          } else {
            keyName = lastValue
          }
        }
      }

      if (keyName) {
        node.computed = false
        node.key = this.startNodeAt(this.lastTokStart, this.lastTokStartLoc)
        node.key.name = keyName
        this.finishNode(node.key, "Identifier")
      } else {
        this.parseClassElementName(node)
      }

      // Optional `?` or definite assignment `!` on a member
      const hasOptional = this.eat(tokTypes.question)
      const hasDefinite =
        !hasOptional &&
        this.type === tokTypes.prefix &&
        this.value === "!" &&
        !this.tsHasLineBreakBefore() &&
        (this.next(), true)

      const isMethodStart =
        !hasDefinite &&
        (this.type === tokTypes.parenL || this.tsIsLt() || kind !== "method" || isGenerator || isAsync)

      if (isMethodStart) {
        const isConstructor = !node.static && this.tsCheckKeyName(node, "constructor")
        const allowsDirectSuper = isConstructor && constructorAllowsSuper
        if (isConstructor && kind !== "method") this.raise(node.key.start, "Constructor can't have get/set modifier")
        node.kind = isConstructor ? "constructor" : kind

        // Abstract methods and overload signatures have no body `{`: parseMethod parses the signature once and flags
        // it, and the member is erased.
        const prevCtor = this.tsInConstructorParams
        const prevSignature = this.tsMethodSignature
        this.tsInConstructorParams = isConstructor
        this.tsMethodSignature = isAbstract || isDeclare ? "required" : "allowed"
        try {
          this.parseClassMethod(node, isGenerator, isAsync, allowsDirectSuper)
        } finally {
          this.tsInConstructorParams = prevCtor
          this.tsMethodSignature = prevSignature
        }
        if (node.value[SIGNATURE] === true) {
          this.semicolon()
          return null
        }
        return node
      }

      // Class field
      this.tsSkipTypeAnnotation()
      if (isAbstract || isDeclare) {
        if (this.eat(tokTypes.eq)) this.parseMaybeAssign()
        this.semicolon()
        return null
      }
      this.parseClassField(node)
      return node
    }

    tsCheckKeyName(node: AnyNode, name: string): boolean {
      const key = node.key
      return !node.computed && ((key.type === "Identifier" && key.name === name) || (key.type === "Literal" && key.value === name))
    }

    // --- Expressions ---

    override parseExprOp(
      left: AnyNode,
      leftStartPos: number,
      leftStartLoc: Position,
      minPrec: number,
      forInit?: boolean,
    ): AnyNode {
      // `expr as Type` and `expr satisfies Type` at relational precedence (7), no line terminator before keyword.
      const AS_PREC = 7
      if (
        AS_PREC > minPrec &&
        !this.tsHasLineBreakBefore() &&
        this.type === tokTypes.name &&
        !this.containsEsc &&
        (this.value === "as" || this.value === "satisfies")
      ) {
        const isAs = this.value === "as"
        this.next()
        if (isAs && this.type === tokTypes._const) {
          this.next()
        } else {
          this.tsSkipType()
        }
        // Acorn reads `**` in parseMaybeUnary, past which `x as T` is: `x as number ** 2` is `(x as number) ** 2`.
        const operand = this.eat(tokTypes.starstar)
          ? this.buildBinary(leftStartPos, leftStartLoc, left, this.parseMaybeUnary(null, false, false, forInit), "**", false)
          : left
        const result = this.parseExprOp(operand, leftStartPos, leftStartLoc, minPrec, forInit)
        Object.defineProperty(result, TS_WRAPPED, { value: true, configurable: true })
        return result
      }
      return super.parseExprOp(left, leftStartPos, leftStartLoc, minPrec, forInit)
    }

    override parseExprAtom(refDestructuringErrors?: AnyNode | null, forInit?: boolean, forNew?: boolean): AnyNode {
      // `abstract class { ... }` expression
      if (this.type === tokTypes.name && !this.containsEsc && this.value === "abstract" && this.tsIsAbstractClass()) {
        const node = this.startNode()
        this.next()
        return this.parseClass(node, false)
      }

      // Decorated class expression: `(@dec class {})`
      if (this.type === atTok) {
        this.tsUnsupported(TS_UNSUPPORTED.decorator)
      }

      // Generic arrow `<T>(x: T): T => ...` or angle-bracket assertion `<T>expr`
      if (this.tsIsLt()) {
        const startPos = this.start
        const startLoc = this.startLoc
        const genericArrow = this.tsTryArrow(startPos, forInit, () => {
          this.tsSkipTypeParameters()
          if (this.type !== tokTypes.parenL) this.unexpected()
          return this.tsParseArrowAfterTypeParams(startPos, startLoc, false, forInit)
        })
        if (genericArrow !== undefined) return genericArrow

        const angleAssertion = this.tsTryParse(() => {
          this.next() // <
          if (!this.eat(tokTypes._const)) this.tsSkipType()
          this.tsExpectGt()
          return true
        })
        if (angleAssertion.ok) {
          this.tsUnsupported(TS_UNSUPPORTED.angleBracketAssertion, startLoc)
        }
      }

      // `async <T>(x: T): Promise<T> => ...`
      if (this.type === tokTypes.name && !this.containsEsc && this.value === "async") {
        const isAsyncGenericArrow = this.tsLookAhead(() => {
          this.next()
          return !this.canInsertSemicolon() && this.tsIsLt()
        })
        if (isAsyncGenericArrow) {
          const startPos = this.start
          const startLoc = this.startLoc
          const genericAsyncArrow = this.tsTryArrow(startPos, forInit, () => {
            this.next() // async
            this.tsSkipTypeParameters()
            if (this.type !== tokTypes.parenL) this.unexpected()
            return this.tsParseArrowAfterTypeParams(startPos, startLoc, true, forInit)
          })
          if (genericAsyncArrow !== undefined) return genericAsyncArrow
        }
      }

      return super.parseExprAtom(refDestructuringErrors, forInit, forNew)
    }

    // As tsc does, `c ? (a) : b => d` is `(a)` and then the alternate: where a conditional's consequent starts, an arrow
    // function with a return type must leave a `:` behind it.
    override parseMaybeConditional(forInit?: boolean, refDestructuringErrors?: AnyNode | null): AnyNode {
      const startPos = this.start
      const startLoc = this.startLoc
      const expr = this.parseExprOps(forInit, refDestructuringErrors)
      if (this.checkExpressionErrors(refDestructuringErrors) || !this.eat(tokTypes.question)) return expr
      const node = this.startNodeAt(startPos, startLoc)
      node.test = expr
      const outer = this.tsConsequentStart
      this.tsConsequentStart = this.start
      try {
        node.consequent = this.parseMaybeAssign()
      } finally {
        this.tsConsequentStart = outer
      }
      this.expect(tokTypes.colon)
      node.alternate = this.parseMaybeAssign(forInit)
      return this.finishNode(node, "ConditionalExpression")
    }

    override parseArrowExpression(node: AnyNode, params: Array<AnyNode>, isAsync: boolean, forInit?: boolean): AnyNode {
      const outer = this.tsConsequentStart
      if (node.start === outer) this.tsConsequentStart = this.start
      try {
        return super.parseArrowExpression(node, params, isAsync, forInit)
      } finally {
        this.tsConsequentStart = outer
      }
    }

    tsParseArrowAfterTypeParams(startPos: number, startLoc: Position, isAsync: boolean, forInit?: boolean): AnyNode {
      const startsConsequent = startPos === this.tsConsequentStart
      const oldYield = this.yieldPos
      const oldAwait = this.awaitPos
      const oldAwaitIdent = this.awaitIdentPos
      this.yieldPos = 0
      this.awaitPos = 0
      this.awaitIdentPos = 0
      this.expect(tokTypes.parenL)
      const params = this.tsParseParamList(false)
      const returnTyped = this.type === tokTypes.colon
      this.tsSkipReturnType()
      if (this.canInsertSemicolon() || !this.eat(tokTypes.arrow)) this.unexpected()
      this.checkYieldAwaitInDefaultParams()
      if (isAsync && this.awaitIdentPos > 0) {
        this.raise(this.awaitIdentPos, "Cannot use 'await' as identifier inside an async function")
      }
      this.yieldPos = oldYield
      this.awaitPos = oldAwait
      this.awaitIdentPos = oldAwaitIdent
      const arrow = this.parseArrowExpression(this.startNodeAt(startPos, startLoc), params, isAsync, forInit)
      if (returnTyped && startsConsequent && this.type !== tokTypes.colon) this.unexpected()
      return arrow
    }

    override parseSubscripts(
      base: AnyNode,
      startPos: number,
      startLoc: Position,
      noCalls?: boolean,
      forInit?: boolean,
    ): AnyNode {
      // Only `async` itself, before any subscript, may start an async arrow.
      let maybeAsyncArrow =
        base.type === "Identifier" &&
        base.name === "async" &&
        this.lastTokEnd === base.end &&
        !this.canInsertSemicolon() &&
        base.end - base.start === 5 &&
        this.potentialArrowAt === base.start
      let optionalChained = false

      while (true) {
        // Postfix non-null assertion `expr!` (no line terminator before `!`)
        if (this.type === tokTypes.prefix && this.value === "!" && !this.canInsertSemicolon()) {
          // `a! / 2` divides.
          this.exprAllowed = false
          Object.defineProperty(base, TS_WRAPPED, { value: true, configurable: true })
          this.next()
          maybeAsyncArrow = false
          continue
        }

        // Generic call / tagged template / instantiation expression: `fn<T>(x)`, `new C<T>(x)`, `tag<T>`...``, `const g = fn<T>`
        if (this.tsIsLt() && !this.tsExprTypeArgsFailed.has(this.start)) {
          const start = this.start
          const typeArgs = this.tsTryParse(() => {
            this.tsSkipTypeArguments()
            if (this.type === tokTypes.parenL || this.type === tokTypes.backQuote) return
            const optionalChainStartsCallOrIndex =
              this.type === tokTypes.questionDot &&
              this.tsLookAhead(() => {
                this.next()
                return this.type === tokTypes.parenL || this.type === tokTypes.bracketL || this.tsIsLt()
              })
            if (
              !isInstantiationFollower(
                this.type,
                this.value,
                this.canInsertSemicolon(),
                optionalChainStartsCallOrIndex,
              )
            ) {
              this.unexpected()
            }
          })
          if (typeArgs.ok) {
            maybeAsyncArrow = false
            continue
          }
          this.tsExprTypeArgsFailed.add(start)
        }

        // Optional generic call / instantiation: `fn?.<T>(x)`
        if (this.type === tokTypes.questionDot) {
          const isOptTypeArgs = this.tsLookAhead(() => {
            this.next()
            return this.tsIsLt()
          })
          if (isOptTypeArgs) {
            this.next() // ?.
            this.tsSkipTypeArguments()
            // `a?.<T>` only exists as the optional call `a?.<T>(...)`.
            if (noCalls || this.type !== tokTypes.parenL) this.unexpected()
            this.next()
            const args = this.parseExprList(tokTypes.parenR, true, false)
            const callNode = this.startNodeAt(startPos, startLoc)
            callNode.callee = base
            callNode.arguments = args
            callNode.optional = true
            base = this.finishNode(callNode, "CallExpression")
            optionalChained = true
            maybeAsyncArrow = false
            continue
          }
        }

        // `async (x: number): Promise<number> => ...`
        if (maybeAsyncArrow && this.type === tokTypes.parenL && this.tsIsTsArrowParen()) {
          const asyncArrow = this.tsTryArrow(startPos, forInit, () =>
            this.tsParseArrowAfterTypeParams(startPos, startLoc, true, forInit),
          )
          if (asyncArrow !== undefined) return asyncArrow
        }

        const element = this.parseSubscript(
          base,
          startPos,
          startLoc,
          !!noCalls,
          maybeAsyncArrow,
          optionalChained,
          !!forInit,
        )

        if (element.optional) optionalChained = true
        if (element === base || element.type === "ArrowFunctionExpression") {
          if (optionalChained) {
            const chainNode = this.startNodeAt(startPos, startLoc)
            chainNode.expression = element
            return this.finishNode(chainNode, "ChainExpression")
          }
          return element
        }

        base = element
        maybeAsyncArrow = false
      }
    }

    override parseParenAndDistinguishExpression(canBeArrow: boolean, forInit?: boolean): AnyNode {
      if (!canBeArrow) return super.parseParenAndDistinguishExpression(false, forInit)

      const startPos = this.start
      const startLoc = this.startLoc
      if (this.tsIsTsArrowParen()) {
        const tsArrow = this.tsTryArrow(startPos, forInit, () =>
          this.tsParseArrowAfterTypeParams(startPos, startLoc, false, forInit),
        )
        if (tsArrow !== undefined) return tsArrow
      }

      return super.parseParenAndDistinguishExpression(true, forInit)
    }

    // Tries a TypeScript arrow at most once per position and context, so arrows nested in the parameters or body of
    // an attempt that fails are never parsed again by every enclosing attempt. Keyed by the current token (`(`, `<` or
    // `async`), as `async (` tries from the `(` an arrow that starts at `async`.
    tsTryArrow(startPos: number, forInit: boolean | undefined, parse: () => AnyNode): AnyNode | undefined {
      const key = `${this.start}:${forInit ? 1 : 0}:${startPos === this.tsConsequentStart ? 1 : 0}`
      if (this.tsArrowFailed.has(key)) return undefined
      const arrow = this.tsTryParse(parse)
      if (arrow.ok) return arrow.value
      this.tsArrowFailed.add(key)
      return undefined
    }

    // Whether the `(` at the current token can start an arrow that needs TypeScript parsing: its matching `)` is
    // followed by `: ReturnType =>`, or by `=>` with a parameter type annotation or `?` directly inside. Plain JS like
    // `((((1))))`, calls like `async(x)` and ternaries like `(a ? b : c)` are left to Acorn.
    tsIsTsArrowParen(): boolean {
      const start = this.start
      if (!this.tsParenArrow.has(start)) {
        this.tsLookAhead(() => {
          try {
            this.tsScanParens()
          } catch (error) {
            if (!(error instanceof SyntaxError) && !(error instanceof UnsupportedTsError)) throw error
          }
        })
      }
      // Not decided when the scan couldn't tokenize reliably: try the arrow (at most once, see tsTryArrow).
      return this.tsParenArrow.get(start) ?? true
    }

    // Scans one balanced `(...)` token run once, recording the arrow verdict for it and every `(` nested in it, so
    // nested parentheses are each decided in O(1) afterwards and the whole expression is scanned in linear time.
    tsScanParens(): void {
      // Open brackets: the start of each `(` (-1 for `{`, `[` and `${`) and whether it holds a parameter type marker.
      const frames: Array<{ start: number; marked: boolean }> = []
      // Whether the previous token may end a type (`x as T<U>`, `x as void`, `x as () => { a: T }`), where the parser
      // reads a following `/` as division but Acorn's tokenizer, scanning ahead, as a regular expression: leave this run
      // undecided.
      let beforeSlash = false
      // Whether an expression could start after the previous token, as Acorn's tokenizer tracks it.
      let afterExprStart = true
      do {
        const type = this.type
        if (type === tokTypes.eof || (type === tokTypes.regexp && beforeSlash)) return
        beforeSlash =
          type === tokTypes._void ||
          ((type === tokTypes.relational || type === tokTypes.bitShift) && String(this.value).startsWith(">")) ||
          (type === tokTypes.braceR && this.exprAllowed)
        // A `!` right after an expression is a non-null assertion (see parseSubscripts): `a! / 2` divides.
        if (type === tokTypes.prefix && this.value === "!" && !afterExprStart && !this.tsHasLineBreakBefore()) {
          this.exprAllowed = false
        }
        afterExprStart = this.exprAllowed
        const top = frames[frames.length - 1]
        if (
          type === tokTypes.parenL ||
          type === tokTypes.braceL ||
          type === tokTypes.bracketL ||
          type === tokTypes.dollarBraceL
        ) {
          frames.push({ start: type === tokTypes.parenL ? this.start : -1, marked: false })
        } else if (type === tokTypes.parenR || type === tokTypes.braceR || type === tokTypes.bracketR) {
          frames.pop()
          if (top !== undefined && top.start >= 0) {
            this.next()
            this.tsParenArrow.set(top.start, this.tsIsArrowTail(top.marked))
            continue
          }
        } else if (top !== undefined && top.start >= 0 && !top.marked) {
          if (type === tokTypes.colon) {
            top.marked = true
          } else if (type === tokTypes.question) {
            this.next()
            if (
              this.type === tokTypes.colon ||
              this.type === tokTypes.comma ||
              this.type === tokTypes.parenR ||
              this.type === tokTypes.eq
            ) {
              top.marked = true
            }
            continue
          }
        }
        this.next()
      } while (frames.length > 0)
    }

    // After a `)`: whether `=>` (for a marked list) or `: ReturnType =>` follows, with no line break before `=>`.
    tsIsArrowTail(marked: boolean): boolean {
      if (this.type === tokTypes.arrow) return marked && !this.tsHasLineBreakBefore()
      if (this.type !== tokTypes.colon) return false
      return this.tsLookAhead(() => {
        try {
          this.next()
          this.tsSkipTypeOrPredicate()
          return this.type === tokTypes.arrow && !this.tsHasLineBreakBefore()
        } catch (error) {
          if (error instanceof SyntaxError) return false
          throw error
        }
      })
    }
  }

  return TsParser as unknown as typeof Parser
}

export { tsPlugin }

/** Parses a TypeScript source into a clean ESTree Program with type-only syntax erased. */
export const parseTypeScriptProgram = (
  code: string,
  options: Options,
  parser: typeof Parser,
): { ok: true; program: Program } | { ok: false; error: Diagnostic } => {
  try {
    return { ok: true, program: parser.parse(code, options) }
  } catch (error) {
    if (error instanceof UnsupportedTsError) {
      return { ok: false, error: unsupportedTsDiagnostic(error.message, error.loc) }
    }
    throw error
  }
}
