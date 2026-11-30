# psychoscript

- This repo is only the language: compiler, VM, runtime, standard library, snapshots, the Promise API and its optional
  Effect adapter (`src/effect/`, `psychoscript/effect`). No tool-specific code; hosts expose functions through `Host` and run programs with `Runtime.make`.
- Host APIs meant for long-running scripts must survive `program.suspend()` / `Runtime.resume()`: keep iteration or
  progress state as plain JSON cursors or handle IDs in VM state (for example `notes({ after: cursor })`) rather than
  open host async iterators or stateful host closures, which cannot be snapshotted and become `LostNative` after
  resume. Only add non-durable host streams when callers explicitly accept breaking across suspend (like
  `StreamingResponse.body`).
- Use Bun. Run one test command at a time. Run `bun run check` before pushing; `bun run test:roundtrip` when touching
  the VM, snapshots or suspend.
- After changing `src/prelude/` or opcodes, run `bun run script/prelude.ts` and commit
  `src/prelude/bytecode.json`.
- test262: sync with `bun run script/sync-test262.ts <checkout>` at the revision in `test/test262/manifest.json`, then
  `bun test test/test262.test.ts`. Update `skipped.txt` with `bun run script/test262-report.ts --write`.
- Keep `interpreter-support.md` and `README.md` in step with behavior changes.
- VM code works on `Value`, not `unknown`. Only `src/effect/` imports `effect` (an optional peer dependency).
- `rust/` is a Rust implementation held to parity with `src/` by recordings made from it; see `rust/README.md`.
- PRs go into `dev` and are squash-merged. Changes to `.github/` need Dax.
