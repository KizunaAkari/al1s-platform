# Developer guide

AL1S uses a Rust platform application with a Vue management UI, QQ and Discord integrations, and Linux/Android terminals. Start with the consumer, then follow its API or event to the owning module.

## Read in this order

| Document | Responsibility |
|---|---|
| [Architecture](design.md) | Runtime ownership, request flow and business invariants. |
| [Compatibility and migration](rust-migration.md) | Persistence, protocol, release and rollback checks. |
| [Workspace map](workspace-map.md) | Directory roles, local-only material and cleanup boundaries. |

These four files are the maintained documentation set. Component READMEs own their build/setup commands. Detailed implementation diaries, storage audits and design originals remain local under `artifacts/documentation-archive-20261206/`; `manifest.json` records their original paths and verified hashes. Archived instructions describe past operations and are not reusable authorization.

Follow applicable `AGENTS.md` files and the user's explicit scope. This guide does not authorize Git publication, deployment, data cleanup, migrations or new host runtimes.

<a id="source-map"></a>
## Find the owner

| Work | Entry point |
|---|---|
| Management UI | [Router](../al1s-frontend/src/app/router.ts) -> [business modules](../al1s-frontend/src/modules) -> [API clients](../al1s-frontend/src/shared/api). |
| Platform HTTP/WS | [Rust routes](../backend/al1s-backend/crates/al1s/src/http.rs), then the matching domain module under `crates/al1s/src/`. |
| Maa validation and compilation | [maa-script crate](../backend/al1s-backend/crates/maa-script). |
| Bot management | Rust `http/bot_services.rs`, `http/bot_rules.rs`, `http/bot_proxy.rs` and their domain modules. |
| QQ features | Retained Python modules under `backend/al1s-backend/al1s/`, especially `bots/`, `bot_ai/`, `bot_drawing/`, `bot_image_search/` and `meme_workshop/`. |
| Discord worker | [TypeScript entry point](../backend/al1s-bot/src/index.ts), platform config provider, bridge and encrypted ingress queue. |
| Device execution | [Linux terminal](../terminals/al1s-terminal-linux/README.md) or [Android terminal](../terminals/al1s-terminal-android/README.md). |
| Database changes | [Alembic migrations](../backend/al1s-backend/migrations), all affected writers and [migration rules](rust-migration.md). |
| Build and delivery | [Deployment guide](../al1s-deployment/README.md), effective Compose files and image selectors. |
| Regression coverage | [CTest suite manifest](../automation-tests/CTestTestfile.cmake), including working directories and fixture requirements. |

<a id="change-gate"></a>
## Working sequence

1. Inspect branch, HEAD, staged, unstaged and untracked work in the root, `al1s-frontend/` and `terminals/`. They are independent repositories; the parent pins exact submodule commits.
2. Read the actual caller, implementation and relevant contract before editing. Resolve behavior or contract ambiguity before changing it.
3. Make the smallest change that meets the confirmed requirement. Keep source, generated output, runtime data and evidence separate.
4. Select verification for the affected boundary. Follow the applicable no-test rule for simple functional edits; do not rebuild the entire system for documentation changes.
5. Recheck the actual diff and secrets before an authorized commit. If child commits change, publish the children before the parent's gitlinks. Never infer deployment from a successful Git push.

<a id="tests"></a>
## Verification entry points

The root [CTest entry point](../CTestTestfile.cmake) selects product smoke tests. Other regression, contract, integration, performance and deployment tests live in `automation-tests/`.

```powershell
# List suites; these commands do not execute them.
ctest -N
ctest --test-dir automation-tests -N

# Run only an appropriate named suite after preparing its prerequisites.
ctest --test-dir automation-tests -R '^discord-regression$' --output-on-failure --no-tests=error
```

For direct runner commands, use the manifest's working directory. Build commands and tool versions belong to the [backend](../backend/al1s-backend/README.md), [frontend](../al1s-frontend/README.md), [Discord](../backend/al1s-bot/README.md), [terminals](../terminals/README.md) and deployment READMEs.

Report source completion, build results, simulated checks, real-device/provider acceptance and deployment separately. State executed cases, failures and skips; old receipts are historical evidence. Keep new run evidence under `artifacts/<component>/` and link the relevant receipt instead of copying transcripts into these guides.
