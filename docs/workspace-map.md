# Workspace map and cleanup boundaries

Paths are relative to the platform checkout. This map identifies ownership and retention rules, not a deletion allowlist. Inspect current files, references, processes, mounts and applicable instructions before cleanup. Git ignore rules do not protect tracked secrets or prove that ignored files are disposable.

## Root directories

| Directory | Purpose | Handling |
|---|---|---|
| `backend/` | Rust platform, retained Python consumers and Discord worker. | Maintained source; Python is not obsolete merely because the app is Rust. |
| `al1s-frontend/` | Vue repository/submodule. | Preserve source, lockfiles and independent Git history. |
| `terminals/` | Linux/Android repository/submodule. | Preserve runtimes, migrations, offline/native inputs and Git history. |
| `al1s-deployment/` | Compose, image recipes, scripts, local configuration, packages and live QQ data. | Mixed source and operational state; never clean wholesale. |
| `automation-tests/` | Regression, contract, integration, performance and deployment source/fixtures. | Maintained inputs; separate them from generated results. |
| `docs/` | Four curated English developer guides. | Only these Markdown files are selected for Git publication. |
| `artifacts/` | Validation evidence, release receipts, diagnostic data and historical build contexts. | Inspect each run; keep unique or referenced evidence. |
| `backups/` | Database, account, configuration and source-history recovery material. | Retain compatible usable recovery sets; age alone is insufficient. |
| `data/` | Local databases, media, imports and device-related material. | Protected data, including currently empty directories. |
| `weights/` | Local model weights. | Required/model-development inputs, not compiler output. |
| `.terminal-assets/` | Offline terminal seed assets, models, dictionaries, native libraries and wheels. | A source clone does not restore them. |
| `.tool-cache/` | Tools/environments plus verification databases, models, training inputs and recovery helpers. | Mixed content; classify children individually. |
| `.test-tmp/` | Test working material and evaluation inputs/results. | May contain models or databases; verify completion and reproducibility. |
| `.pytest_cache/` | Pytest bookkeeping. | Usually regenerable after its process finishes; check exact contents. |
| `Testing/` | CTest/pytest output and temporary working directories. | Preserve needed failed-run evidence; inspect links and active consumers. |
| `.agents/` | Local project skills. | Agent workflow/configuration, not product cache. |
| `.git/` | Root Git objects, refs, index and worktree registrations. | Never delete manually as workspace cleanup. |
| `logging/` | A legacy local stub can exist here. | The maintained Python logging source is `al1s-deployment/logging/`; verify references/mounts before retiring any stub. |

The root and its two submodules have independent histories. Check all three before Git operations, and preserve exact parent gitlinks. Registered worktrees outside this checkout need their own size, unique-commit and dirty/untracked-file inspection.

## Maintained source subtrees

| Path | Owner / role |
|---|---|
| `backend/al1s-backend/crates/al1s/src/` | Runtime and HTTP entry points, then domain modules for tasks, terminals, Bots, Maa, media, notifications, component operations and retained logs. A module can have both a sibling `.rs` file and a directory. |
| `backend/al1s-backend/crates/maa-script/` | Maa validation, canonicalization and compilation. |
| `backend/al1s-backend/migrations/` | Alembic environment and full upgrade chain. Old revisions remain inputs. |
| `backend/al1s-backend/contracts/` | Shared protocol/DSL examples. |
| `backend/al1s-backend/al1s/` | Retained Bot features, persistence adapters, migration/ops utilities and reference contracts. Verify actual image/import consumers before retirement. |
| `backend/al1s-backend/artifacts/` | Older component-local evidence. It is not Cargo output. |
| `backend/al1s-bot/src/` | Discord entry point, platform configuration, bridge, health, event listeners, meme integration and encrypted ingress. |
| `al1s-frontend/src/app/` | Application shell and router. |
| `al1s-frontend/src/modules/` | Business pages: authentication, Bots, Maa, tasks, terminals, notifications, lineup, overview and maintenance. |
| `al1s-frontend/src/shared/` | API clients, shared components and presentation/UI helpers. |
| `al1s-frontend/src/assets/`, `public/` | Shipped frontend inputs; `public/` is relative to the frontend repository. |
| `terminals/al1s-terminal-linux/al1s_terminal/` | Device runtime, transport, persistence, execution/providers, interaction, recognition and host management. |
| `terminals/al1s-terminal-linux/terminal_deployer/` | Restricted upgrade/recovery implementation, not deployment output. |
| `terminals/al1s-terminal-linux/migrations/` | Supported terminal database upgrade chain. |
| `terminals/al1s-terminal-linux/tools/lineup/` | Asset preparation, training, ONNX export, RKNN conversion and template provenance. |
| `terminals/al1s-terminal-android/app/src/main/java/`, `native/`, `res/` | Android/Kotlin source, native bridge and resources under `app/src/main/`. |
| `terminals/al1s-terminal-android/app/src/main/jniLibs/`, `assets/` | Required prebuilt libraries, models and third-party assets/licenses under `app/src/main/`. These are not disposable build products. |
| Product `tests/` or `app/src/test/` | Product smoke entry points. Broader gates and fixtures belong in `automation-tests/`. |

Important files: `Cargo.toml`/`Cargo.lock` own Rust dependencies; `pyproject.toml` and Python lockfiles own retained Python; `package.json`/`package-lock.json` own Node dependencies; Gradle/CMake files own Android/native builds. Keep manifests, checksums, migration configuration and `.dockerignore` files with their source.

## Deployment and runtime data

Base: `al1s-deployment/`.

| Path | Purpose / boundary |
|---|---|
| `compose/` | Platform definitions and overlays. The effective deployment can combine several files and environment selectors. |
| `compose/tls/`, `compose/mosquitto/config/` | TLS/gateway/broker configuration. Generated keys/certificates and dynamic-security state can be active identities. |
| `platform/`, `ops/`, `storage/` | Image recipes and service entry/health/recovery tools. Actual persisted data is in mounted storage. |
| `bots/` | Bot Compose, recipes, source-preparation tools, dependency locks and image selectors. |
| `bots/llbot-data/` | Live QQ accounts, sessions and feature data. Exclude from general cleanup and publication. |
| `bots/.selector-state/` | Selector journals/locks; check operation state before retirement. |
| `linux/` | ARM64 Compose and host-management service/install definitions. Source files do not authorize starting a host service. |
| `component-maintenance/`, `logging/` | Maintenance tools and retained-log compatibility source. |
| `comfy-resources/al1s_resources/` | ComfyUI nodes, routes, inspection and resource integration. |
| `scripts/`, `tools/` | Management, import/export, TLS, rotation, recovery and delivery utilities. Read before running; many mutate state. |
| `packages/android/` | Prepared APKs and checksum sidecars. Version retention is separate from hash-based deduplication. |
| `packages/linux/` | Host-manager distributions, offline inputs and local configuration. Public trust material can be a live mount. |
| `packages/components/runtime/` | Runtime configuration, environments, operation journals and state. Never classify the whole path as cache. |
| `packages/platform/` | Prepared delivery material; inspect manifests and consumers. |
| Legacy `contract-tests/`, `tls/` stubs | Can contain residual caches or empty mount-path directories. Actual tests are in `automation-tests/deployment/`; actual gateway TLS source is under `compose/tls/`. Recheck before cleanup. |
| Environment files and image selectors | Local secrets, routing and selected runtime versions. Preserve effective values; publish sanitized examples only. |

**Docker storage is separate from this tree.** Images hold program files; volumes hold PostgreSQL, MQTT, SeaweedFS, logs and Discord state. Bind mounts can expose configuration, account data or an entire ancestor directory. A Docker Desktop virtual disk has a different physical lifecycle from workspace files and Docker's logical accounting. Inspect current mounts and references; a directory cleanup is not permission for prune, volume removal or VHDX compaction.

## Protected local inputs and evidence

- `data/control-center.db` is retained local/legacy data, not the current PostgreSQL volume. Other `data/` paths include failure/feedback media, recordings, screens, terminal-deployment material and investment imports.
- Root `.terminal-assets/` is a seed collection. `terminals/al1s-terminal-linux/.terminal-assets/` is the terminal build bundle; preserve the requirements in `tools/assets-arm64.sha256`. A file named `keys.txt` here can be an OCR dictionary, not a credential.
- `.tool-cache/al1s-pg17-single/` contains database/tooling and SQL evidence. Training and OCR subdirectories contain model inputs/outputs. Their names do not make them disposable.
- `artifacts/layout-index.json` is a historical evidence index. Consult later cleanup/archive references before assuming an old path still exists.
- `artifacts/documentation-archive-20261206/` preserves the previous seven Markdown documents and three design originals byte-for-byte. Its manifest is local-only. Links and commands inside those snapshots retain their historical context.
- `backups/project-records-20261119.zip` contains earlier contracts and release records. Source bundles and old-worktree archives can contain unique unpublished work.
- A `.dump.json` or `.dump.toc` can remain after its dump was retired. It is metadata, not a restorable database. Verify the actual replacement payload and compatible schema/configuration.

## Cleanup decisions

| Candidate | Evidence needed before authorized removal |
|---|---|
| `target/`, `dist/`, `build/`, `.gradle/`, `.kotlin/`, `.cxx/` | Exact output path, no active consumer/mount, reproducible source and required offline inputs. Preserve native/model source assets. |
| `node_modules/`, virtual environments, analysis/bytecode caches, `*.egg-info/` | Standard dependency content, no unique modifications/results and a usable restoration path. Inspect shared links and current processes. |
| Duplicate source or package | Cryptographic equality or retained Git objects/commits, including unique refs and dirty/untracked files. Equal size or similar names are insufficient. |
| Historical validation material | Necessary receipts, screenshots, fixtures, datasets and accepted results are retained or explicitly retired. An incomplete historical build tree is not necessarily a reusable baseline. |
| Database/account/configuration backup | A usable compatible recovery set or an explicitly retired recovery boundary. Keep required keys, schema, image and configuration context together. |
| Unknown/mixed directory | Establish ownership and contents first; preserve unresolved items. |

Resolve absolute targets, inspect every ancestor and descendant for links/junctions, and check parent-directory mounts. Do not traverse links while measuring or deleting. Freeze the selected paths/hashes, stop on concurrent changes, preserve recovery references and verify the retained state afterward. Do not modify ACLs or invent permission from a previous receipt. Record actual results under `artifacts/`; keep operational snapshots out of this guide and out of source publication.
