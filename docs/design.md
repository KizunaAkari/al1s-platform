# Architecture and business contracts

The platform application on `main` is the Cargo workspace in `backend/al1s-backend/`. `crates/al1s/` owns the runtime; `crates/maa-script/` provides `al1s-maa`. The platform image also contains the compiled Vue UI. Retained Python, Discord TypeScript, Linux Python and Android Kotlin/native code still have active responsibilities.

This document describes the architecture and accepted behavior. Actual deployed digests, accounts, measurements and release receipts are local operational evidence.

<a id="container-ownership-and-migration"></a>
## Runtime ownership

| Container / job | Responsibility |
|---|---|
| `al1s-platform-app` | Rust HTTP/WS APIs, scheduling, MQTT integration, Maa, media, notifications, static UI and retained-log ingestion/reads. No Docker socket. |
| `al1s-platform-gateway` | TLS termination and UI/API/WS, S3 and restricted maintenance routing. |
| `al1s-platform-ops` | Existing Python operations, Docker socket access, maintenance locks, journals, backups and recovery while the app is stopped. |
| `al1s-platform-db` | PostgreSQL transactions and durable business records. |
| `al1s-platform-mqtt` | Terminal sessions, broker ACLs and persisted broker state. |
| `al1s-platform-storage` | SeaweedFS roles and object storage, with independent data ownership. |
| `al1s-platform-migrate` | One-shot Alembic job using its compatible migration image. |
| `al1s-bot-qq` | QQ client/protocol and retained Python Bot features with persistent account data. |
| `al1s-bot-discord` | Sapphire/discord.js worker, encrypted SQLite ingress and Python feature backend. |

The platform has six persistent services plus the migration job. Bots belong to the separate Bot Compose project; Linux terminals run on their device hosts. Historical containers can remain registered for recovery. Do not rename or remove them from a count alone.

The [platform Dockerfile](../al1s-deployment/platform/Dockerfile) separates Node/Vue and Rust build stages, then joins their outputs in `rust-runtime`. Cargo inputs and frontend inputs have separate cache boundaries. `migration` remains a separate target. Building an image does not start services or migrate data.

## Request and data flow

| Flow | Owning path and invariant |
|---|---|
| Browser -> gateway -> app | Vue calls shared API clients; Rust routes enforce permissions. API/WS routing precedes static fallback. Deep links serve `index.html` with `no-store`; unknown APIs and missing assets retain their errors. |
| Task admission -> scheduling -> delivery | Persist the accepted request/snapshot, materialize work and deliver through the terminal/MQTT contracts. Keep leases, idempotency and unknown outcomes explicit. |
| Terminal -> platform -> object storage | Identities and credentials remain distinct from device identifiers. Media receipts and hashes establish completed transfers; preserve retry/reconciliation state. |
| Bot -> platform | Worker credentials authenticate configuration, versioned rule reads, heartbeat and ingress. Provider tokens remain server-side or in the authorized runtime, never browser code. |
| Operations -> Docker | Only the registered operations boundary performs controlled updates. Preserve names, effective Compose inputs, locks, selectors and rollback journals. |

Core entry points are indexed in the [developer guide](README.md#source-map). PostgreSQL and object storage own business data; the workspace directory is not a substitute for their volumes. API/UI handlers must not own SQL or long external operations inside database transactions.

<a id="backend-lifecycle-and-initialization"></a>
## Startup, readiness and shutdown

Validate static configuration, open retained logging and bind UDP before waiting for PostgreSQL/S3. Stay live while dependencies initialize, but withhold business APIs and work claims until readiness succeeds. Use bounded attempts and capped backoff. Invalid configuration or a confirmed incompatible schema is fatal.

On shutdown, withdraw readiness, stop new admissions/leases, drain or relinquish work, stop UDP intake, flush accepted records and join tasks within the configured stop budget. The platform design allows a 380-second drain inside its 390-second Compose grace period. Preserve safe archive-import interruption and transaction settlement.

Alembic owns schema changes. App startup verifies the expected revision and performs idempotent S3 initialization. The manual `al1s s3-init` command uses the same storage logic. Do not silently replace Alembic or retire the migration image.

## Retained operational logs

The Rust app owns the log writer and in-process reader on `/var/lib/al1s-logs`. Preserve the existing `log-collector` alias, UDP port ownership and the `occurred_at` / `syslog_b64` envelope. Keep receiver diagnostics outside the ingestion loop. UDP is best effort; downtime/loss claims require measurement.

The read contract retains a seven-day window, an 8 MiB scan budget, a 100-row cap, ordering, source/level filters, redaction and `scan_limited`. Read beyond the newest 64 KiB when necessary within the shared budget. Preserve `no-store`, the 20-second read deadline and HTTP 503 / `bot_logs_unavailable` behavior.

QQ and Discord views see their own Bot plus approved shared platform sources. Platform operational logs have their own admin view. Linux terminal logs remain a separate host-manager API. The retired ops log route is not a new fallback. See [log compatibility](rust-migration.md#platform-operations-logs).

<a id="qq-handoff"></a>
## QQ contracts

The QQ runtime retains its native client and account mount. Platform calls, destination permissions, send receipts and restart behavior must stay compatible. An unknown send outcome remains unknown; do not replay it automatically.

### Conversation memory

- Recent group history shares the latest nine turns. Long-term recall is scoped by service, Bot account, conversation and actual sender; a group member recalls only their own entries in that group.
- Clearing recent conversation history preserves long-term memory. Explicit remember/correct/forget operations retain source-message identity. The current per-speaker scope limit is 128 entries; existing entries are not silently evicted.
- The retained memU integration stores SQLite under the Bot data mount and uses local CPU embeddings to retrieve up to four candidates. Recall candidates are transient and excluded from saved conversation history.
- Corrections update fact text and searchable segments in one transaction. Keep chat-provider calls outside that transaction. Preserve reopen, idempotency, correction and forgetting behavior across restarts, image changes and model-provider changes.

### Drawing and history

| Contract | Preserve when changing the feature |
|---|---|
| Presets and commands | Preset UUIDs remain stable. Numbered commands are stable within each engine. `/wf`, `/pp` (also `/p2p`) and `/gpt` select their configured defaults; numbered forms select a specific preset. Preserve accepted group mention-prefix handling and authorization. |
| History cleanup | Freeze eligible loaded row IDs after one confirmation. Support individual/range/all selection; process at most 50 per batch and stop after an unconfirmed result. |
| Image limits | Drawing reference, intermediate and output images allow up to 16 MiB and 4096 pixels per dimension. Preserve original valid dimensions; report size, dimension and format failures separately. Other tools keep their own limits. |
| Availability and time budget | A local preset is usable after its node/model dependency check passes. The 30-minute ComfyUI execution limit starts when execution begins, not when the task enters the queue. |
| Optional refinement LoRA | Restore original model/CLIP inputs when empty. Pin the checked workflow revision. Remember trigger words by service and LoRA filename, snapshot them at admission, and add missing tags only to the enabled refinement positive prompt. Zero strengths add no tags. |
| Stage parsing | Unmarked text targets the edit stage. `/2` and the existing completion marker start refinement. Preserve literal slashes in numbers, URLs and longer numeric path components. |
| Prompt routing | Each workflow revision routes each stage directly or through its selected prompt profile. Each model sees only its stage text. Nonempty stages pin model revisions; empty stages retain preset conditions. |
| Prompt generation | Each call has a 30-second deadline including SDK retries. Preserve names and quoted lettering. A refinement result still containing untranslated descriptive text after one correction fails before sampling. Merge explicit shared negatives afterwards. |
| Database contention | Reuse the same generated result when retrying its database transaction. Persistent contention produces a specific failure before sampling; do not repeat the model call inside the transaction. |
| Engine-specific prompts | Krea/MOSS use natural descriptions, SDXL uses tags, Qwen uses edit instructions. Removal/replacement/preservation stay in the positive edit prompt; leave the edit negative empty unless specified. Preserve supplied character details without invention. |
| Qwen Turbo | CFG 1 is supported. At CFG 1 the first-stage negative conditioning is ignored by ComfyUI; second-stage negative conditioning remains active. |
| Intermediate output and moderation | Retain the first-stage decode with integrity, visibility, moderation and deletion records; QQ sends the final result. Historical tasks need not have intermediates. Green mode requires matching moderation, including before delivery after a mode change; unaudited intermediates stay hidden. R18 records moderation as not required. |
| Optional regional edit | `/pp13` can use the existing vision model to select a shared crop, expand context, run both stages and composite results. Uncertain/global/invalid localization falls back to full-frame editing. Keep one managed GPU job and preserve pixels outside the crop/feathered edge. |

Implementation owners are `al1s/bot_ai/`, `al1s/bot_drawing/`, `al1s/meme_workshop/` and `al1s-deployment/comfy-resources/`. Preserve each accepted task's input snapshot and existing execution contract.

<a id="discord-handoff"></a>
## Discord contracts

Keep Sapphire/discord.js and the encrypted SQLite queue in the existing Discord container. Retain Worker identity, configuration versions, heartbeats, rule versions, HTTP 202 acknowledgement, retry and quarantine semantics. See the [platform client](../backend/al1s-bot/src/platform-config-provider.ts).

Once valid configuration is available, the initial rule fetch retries transient platform/network failures with cancellable backoff before the Discord Gateway connects. Authentication failures and invalid rule payloads fail startup. Shutdown cancels the request or delay. Periodic refresh remains single-attempt and retains the last valid rule snapshot. Container liveness is separate from actual Gateway readiness.

<a id="rollback-floor"></a>
## Release and rollback

Preserve container/project names, mounts, identities and effective Compose arguments. A same-topology image rollback requires a compatible schema and data contract. Returning across the original Python-to-Rust topology cut requires the complete recorded Compose, images, selectors, schema and log ownership set; an old image alone is insufficient.

Keep ops able to recover the app independently. Use the pinned migration image for existing backup/key-rotation utilities, PostgreSQL tooling for database dumps, and the existing maintenance locks and journals. Never restore an old database merely to roll back program files. Details are in [compatibility checks](rust-migration.md#cutover-and-later-scope).

<a id="implementation-sync-list"></a>
## Scope boundaries

Keep Compose, image selectors, actual command arguments, probes and test registration aligned with the delivered behavior. Source completion, a successful build and live deployment are different claims.

Ops rewrites, Linux language migration, shared browser/native Maa bindings and Alembic retirement remain separate decisions. Remote resource monitoring is deferred: the selected direction is a host probe and remote storage/dashboard, independent of the existing operational-log viewer. New host processes or containers require the applicable approval and measured operational justification.
