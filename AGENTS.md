# AI Agent Instructions

The project is not finalized yet: no backward compatibility or migration path for any update, SQLite included, to avoid unnecessary complexity. The exception is the PostgreSQL database, which holds data in its final form for long-term use.

## Project layout

- Backend: Rust (axum + sqlx) at the repo root (`src/`), one binary `save_audio_stream` with `record`, `receiver` and `inspect` subcommands among others. Every build, debug included, embeds the frontend (`build.rs` runs `bun run build` → `src/web.rs`).
- Frontend: Vite + React + TypeScript in `frontend/`. Package manager: `bun` (never npm), at the version `packageManager` names in `frontend/package.json`, which CI reads too.
- Python is only for standalone scripts: there is no Python project or shared environment. Run the ones under `scripts/` with `uv run`; each declares its own requirements in its `# /// script` header.
- Design docs are in `docs/`; packaging and releases in `packaging/README.md`.

## Validation commands

Run these before reporting a task complete. All must exit clean.

### Backend (run from repo root)

```
cargo clippy --all-targets -- -D warnings
cargo test
```

Rust is kept as `cargo fmt` formats it under `rustfmt.toml`, and CI checks it. A `cargo fmt` reformat alone runs
neither of the above.

When a change touches sync, leases or the PostgreSQL code, also run the sync tests against a real Postgres (a throwaway
container; needs podman or docker, or `TEST_POSTGRES_URL`):

```
./scripts/run-sync-tests.sh
```

### Frontend (run from `frontend/`)

```
bun run lint       # biome check (lint + format + import sort)
bun run typecheck  # tsc -b
```

To auto-fix lint/format/import issues: `bun run lint:fix`.

## Running locally

Don't run by default, but if you do need to run, use these commands from the repo root:

```
cargo run -- inspect path/to/show.sqlite   # whole app at http://localhost:16000
bun run --cwd frontend dev                 # optional: hot reload on :5173, proxies /api → :16000
```

After a frontend change, rerun `cargo run` (or `cargo build`) before checking it on the server's own port: the bundle is compiled into the binary.

## Conventions

- The package version lives only in `Cargo.toml` and `Cargo.lock`; bump it with `uv run scripts/bump_version.py <version>`. `frontend/package.json` has no version field.
- Use `tmp/` for temporary files (gitignored).
