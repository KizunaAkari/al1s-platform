# Compatibility and migration checks

The Rust platform is the source baseline. This file retains the compatibility and release checks that still apply after the initial cutover; it is not a claim that every gate has just passed. Historical plans and execution diaries are local evidence under `artifacts/documentation-archive-20261206/`.

## Scope a change

Read the [architecture](design.md), the actual caller and the affected writers. Preserve externally visible errors, authorization, ordering, cursor behavior, package bytes, persistence and retry semantics. Check source parity only where a retained implementation is an actual reference or consumer.

Use the [CTest manifest](../automation-tests/CTestTestfile.cmake) for exact suite names, commands, working directories and prerequisites. Product roots retain smoke tests; broader cases and fixtures belong in `automation-tests/`. Do not run deployment or hardware fixtures without the appropriate environment and authorization. A registered, skipped or empty suite is not acceptance.

## Data and protocol boundaries

| Boundary | Required evidence when affected |
|---|---|
| PostgreSQL schema | Actual deployed `alembic_version`, full migration chain, all writers, fresh installation and supported upgrade paths. Preserve valid existing data and compatible recovery material. |
| Persistence | Typed fields for filtering, joins, ordering, ownership and references; explicit transactions, concurrency, retries, idempotency and deletion semantics. Review query counts/plans at representative and 100x scale. |
| Maa compiler | Ordered validation errors/JSON pointers, canonical hashes, provider/resource bindings and exact task-package bytes at real consumers. [Contract examples](../backend/al1s-backend/contracts/maa-dsl-v2.examples.json) and [Rust compiler cases](../automation-tests/rust/maa_compiler.rs) are starting points. |
| Component inventory | Admin access, offline/missing profiles, cursor ordering and `limit + 1`. Preserve batching; the two-page gate expects two SQL queries. Check the [PostgreSQL fixture](../automation-tests/rust/component_postgres.rs), not a structural performance claim. |
| Terminal delivery | Registration and credentials, broker transport, frozen package compatibility, durable facts, idempotent acknowledgements and recovery after interruption. Hardware acceptance remains separate. |
| Discord | Registration/configuration, initial rule readiness, heartbeat, versioned matches, encrypted queue, HTTP 202 replay and quarantine. Temporary startup failures must not bypass rules or reject valid configuration. |
| QQ | Authenticated group/private operations, configuration persistence, account identity and send receipts. Preserve unknown outcomes across restart. Do not send real test messages without authorization. |
| Models and UI | Preserve asset versions/checksums and real frontend consumers. Rendering, synthetic data and actual device/provider acceptance are distinct evidence. |

## Database ownership

Alembic in the migration image remains the schema owner. Keep `migrations/versions/`, `alembic.ini`, the compatible image selector and every supported upgrade step. Run authorized migrations before app readiness on a schema-changing release. The Rust app verifies the schema; it does not silently adopt or reset it.

Retiring Alembic requires a separate decision, a recoverable baseline, all-writer verification, and proof for fresh installs, adoption at the supported revision and idempotent reruns. A proposed future `baseline.sql` is not permission to remove today's migrations.

Do not use production databases for destructive tests. PostgreSQL gates that assume empty state need isolated fixtures. Historical downgrade tests may require a specific starting revision; read the case before running it.

<a id="platform-operations-logs"></a>
## Retained-log compatibility

Preserve the seven-day window, 8 MiB scan budget, 100-row limit, filters, ordering, redaction and `scan_limited`. Cases must include records crossing the initial 64 KiB read boundary, malformed rows, oversized messages, expiry and unchanged input hashes.

Check both direct app events and Docker/container UDP paths. Preserve the envelope, service tags, public Bot endpoint contracts, platform admin source allowlist, `no-store` and unavailable/limited/empty distinctions. Linux's separate log endpoint is not replaced by the platform reader.

Only one writer may own the retained volume and UDP port during a handoff. Drain/stop writers before ownership changes. The [ownership utility](../backend/al1s-backend/al1s/components/host/retained_log_handoff.py) preserves segment contents, modes and groups; verify the exact volume and stopped writers before an authorized invocation. Measure actual restart gaps and loss rather than repeating an estimate.

<a id="cutover-and-later-scope"></a>
## Release and recovery gates

1. Read the latest local release receipt and naming contract. Compare actual images, effective Compose files/environment inputs, command arguments, mounts and identities with the intended target.
2. Keep independent Vue and Cargo build inputs. Select `rust-runtime` explicitly for the app and `migration` for Alembic; legacy Python app targets are not the Rust runtime. Validate required offline inputs before building.
3. Hold the applicable existing maintenance locks and verify relevant work is idle before a runtime change. Preserve selectors and a compatible rollback image. Do not introduce another container or host service to avoid the approved operational boundary.
4. Validate delayed dependency startup, readiness admission, shutdown flush and compatible S3 initialization when those paths change. The app must stay live during temporary dependency failure without accepting business work too early.
5. Preserve ops probes and recovery: `al1s version <component>` returns a matching JSON identity/version on exit 0, unsupported components use exit 2, execution failures use exit 1. Reject malformed or mismatched probe output.
6. Keep backup/key-rotation utilities on the pinned compatible migration image. Verify archive payloads and checksums, not only filenames or TOC metadata. Existing key rotation requires writer quiescence, the database fence and coordinated environment activation; it is a separately authorized operation.
7. For the original topology transition, restore Compose, ops/app images, selectors, schema and log ownership together. For later image-only rollback, prove schema/state compatibility. Do not overwrite newer business data with an older dump as a routine rollback.
8. Verify the delivered file/image identity and affected public behavior after deployment. Preserve unaffected service identities and report unresolved acceptance separately.

Relevant existing gates include `p0-runtime-compose`, `p0-syslog-routes`, `p0-first-cut-rollback`, `p0-ops-upgrade`, `p0-terminal-roundtrip`, `p0-notification-provider`, `p0-discord-worker` and `p0-qq-runtime`. Their fixtures use explicit opt-in environment variables and disposable identities/data. Read the registered runner before enabling one; never substitute live accounts for fixtures.

<a id="platform-resource-monitoring"></a>
## Deferred monitoring and other future work

The selected monitoring direction is Grafana Alloy with embedded cAdvisor on the Docker host, authenticated remote write, and storage/Grafana on another computer. Deployment and feasibility remain separate work; reuse a compatible receiver where available, with VictoriaMetrics as a candidate rather than an installed dependency. Verify Docker Desktop visibility, required privileges, service identity and collection overhead first. CPU is a rate, memory/cache and process VSZ are different measurements, and network send/receive counters need explicit units and sample age. Existing platform operational logs do not depend on that future rollout.

Ops replacement, Linux ARM64 rewrites and browser/mobile Maa bindings also require their own consumers, specifications and acceptance. Do not turn an archived migration plan into authorization for those changes.
