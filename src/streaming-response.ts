/**
 * A value a host function can return to give the program a streaming, `Response`-like object (with `Headers`).
 * A live web `Response` a host function hands the program, whose body the host streams for the lifetime of the run.
 * The program sees a `Response`: `type`, `url`, `status`, `statusText`, `ok`, `redirected`, `headers`, a live
 * `bodyUsed`, `text()`, `json()`, `bytes()`, `arrayBuffer()`, `clone()`, and a `body` it can read with a reader
 * (with `closed`) or `for await`. `blob()`, `formData()` and the body's `tee`, `pipeTo` and `pipeThrough` throw a
 * TypeError: the runtime has no Blob, FormData or WritableStream.
 *
 * A suspend fails with a `SuspendError`, leaving the run running, while the state it would save still reaches the
 * response, its body, or a reader or iterator taken from it, and the body can still deliver data: a resumed run would
 * find them lost. Reachability is what the snapshot would save, so a response the program dropped never blocks, nor
 * one whose body it read to the end (with a body method, a reader or `for await`) or cancelled. An idle `session.save()` still saves a held response as lost, which throws when used after a restore.
 */
export class StreamingResponse {
  readonly #response: Response
  readonly #redirected: boolean
  constructor(response: Response, redirected = response.redirected) {
    this.#response = response
    this.#redirected = redirected
  }

  get response(): Response {
    return this.#response
  }

  get redirected(): boolean {
    return this.#redirected
  }

  /** Whether a value is a genuine StreamingResponse, not a forged prototype or a Proxy. */
  static is(value: unknown): value is StreamingResponse {
    return typeof value === "object" && value !== null && #response in value
  }

  /** The private response and redirected values of a genuine StreamingResponse, or undefined for anything else. */
  static unwrap(
    value: unknown,
  ): { readonly response: Response; readonly redirected: boolean } | undefined {
    if (typeof value !== "object" || value === null || !(#response in value)) return undefined
    return { response: value.#response, redirected: value.#redirected }
  }
}
