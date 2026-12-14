import { type AstNode, rangeError } from "./model.js"

// The timeout only fires between interpreter steps, so a single built-in must not be able to materialize an
// unbounded value. These bound what one call may build; programs cannot reach such sizes any other way.

/** Longest string a built-in or operator may produce. */
export const MAX_STRING_LENGTH = 1 << 24
/** Longest array a built-in may create or grow to. */
export const MAX_ARRAY_LENGTH = 10_000_000
/** Longest array JavaScript permits (2^32 - 1); sparse index writes can reach it without dense allocation. */
export const MAX_SPARSE_ARRAY_LENGTH = 4_294_967_295
/** Most promises that may be pending at once. */
export const MAX_PENDING_PROMISES = 10_000
/**
 * Deepest nesting a value may have when it crosses to or from the host, or `JSON.stringify` copies it on its fast path,
 * unless `limits.maxValueDepth` says otherwise.
 */
export const DEFAULT_VALUE_DEPTH = 256
/** The most `limits.maxValueDepth` may be: those copies recurse once a level. */
export const MAX_VALUE_DEPTH_LIMIT = 256
/** The depth the prelude walk (a result holding a promise or a `toJSON`, `JSON.stringify` with a replacer) allows, at the least. */
export const WALK_DEPTH = 100

/**
 * Most bits a BigInt may have besides its sign: it lies in [-2^MAX_BIGINT_BITS, 2^MAX_BIGINT_BITS). Past about a
 * million bits, one multiplication, division or decimal conversion can take tens of milliseconds. Firefox and Safari
 * refuse BigInts past 2^20 bits, and Firefox sizes a sum, a negation and parsed hex with one spare 64-bit digit, so
 * one digit under 2^20 is the most at which they can make and restore every BigInt in range.
 */
export const MAX_BIGINT_BITS = (1 << 20) - 64
const maxBits = BigInt(MAX_BIGINT_BITS)

// Shifting right by the limit leaves 0 or -1 for a BigInt that fits, without building a 2^20-bit bound (which Firefox
// and Safari refuse) or copying a negative value to compare its magnitude.
export const fitsBigIntSize = (value: bigint): boolean => {
  const high = value >> maxBits
  return high === 0n || high === -1n
}

/** What to throw for an error from BigInt work: the program's RangeError for the one Firefox and Safari throw past 2^20 bits. */
export const bigIntLimitError = (error: unknown, node?: AstNode): unknown =>
  error instanceof RangeError ? rangeError("Maximum BigInt size exceeded", node) : error

export const checkBigIntSize = (value: bigint): bigint => {
  if (!fitsBigIntSize(value)) throw rangeError("Maximum BigInt size exceeded")
  return value
}

export const checkStringLength = (length: number): void => {
  if (length > MAX_STRING_LENGTH) throw rangeError("Invalid string length")
}

export const checkArrayLength = (length: number): void => {
  if (length > MAX_ARRAY_LENGTH) throw rangeError("Invalid array length")
}
