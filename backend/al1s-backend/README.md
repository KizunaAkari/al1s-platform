# AL-1S Platform Backend

The platform application on `main` is the Rust Cargo workspace in this directory.
`crates/al1s/` owns the platform runtime and HTTP/WS routes; `crates/maa-script/`
provides the `al1s-maa` script library. The Vue frontend is packaged with the Rust app.
See the [platform entrypoint](../../README.md) and [deployment guide](../../al1s-deployment/README.md).

## Local checks

Use Rust 1.100 or later and the checked-in `Cargo.lock`. From this directory:

```sh
cargo check --workspace --locked
cargo nextest run --workspace --locked --no-tests fail
```

With cached dependencies, add `--offline`. Some integration cases are explicitly
ignored because they require isolated PostgreSQL, containers, or external adapters;
their absence is not acceptance of those paths. Regression cases and fixtures live
in `../../automation-tests/`. From the platform workspace root, list them with:

```sh
ctest --test-dir automation-tests -N
```

Run only the selected gate after preparing its documented prerequisites. The
Python `al1s/` tree remains available for migration, ops compatibility and reference
checks. `requirements.lock`, `requirements-dev.lock` and `pyproject.toml` describe
those Python tools, not the Rust application's dependency graph. Review dependency
intent and the resolved Python lockfiles together when upgrading these tools.

## Container build

Run these commands from the **platform workspace root**, using the explicit targets:

```sh
docker build -f al1s-deployment/platform/Dockerfile --target rust-runtime -t al1s-platform-app:local .
docker build -f al1s-deployment/platform/Dockerfile --target migration -t al1s-platform-migrate:local .
```

The Rust image runs `al1s serve`, includes Vue static assets and uses `al1s healthcheck`.
It exposes HTTP port 8000 and UDP log ingestion on 15144. The app runtime contains
neither Python nor Supervisor. Use `al1s s3-init` for the existing storage initializer.

The current migration path still uses the dedicated Alembic image and preserves
`alembic_version` and the full upgrade chain. Run the compatible migration job before
app readiness on fresh installations or schema-changing upgrades. The Dockerfile's
legacy `runtime` target and this directory's older Python Dockerfile are not the Rust
app target; select `rust-runtime` explicitly. Building an image does not start it,
migrate a database, or validate a running deployment. Keep real credentials in local
environment files or deployment secret storage; `.env.example` contains placeholders.
