# AL-1S

AL1S provides phone-script editing, scheduled execution, result inspection, and QQ/Discord integrations. Linux terminals control devices through ADB; Android terminals can connect directly to the platform.

The platform application on `main` is the Rust Cargo workspace in `backend/al1s-backend/`, containing `al1s` and `al1s-maa`. The app image includes the Vue frontend. Alembic, ops compatibility and Bot features retain their Python consumers; Discord, Linux and Android keep their respective runtimes.

Clone the complete workspace with its two independent submodules:

```sh
git clone --recurse-submodules https://github.com/KizunaAkari/al1s-platform.git AL1S
cd AL1S
```

Start with the [developer guide](docs/README.md), [architecture](docs/design.md) and [workspace map](docs/workspace-map.md). Installation and container builds are owned by the [deployment guide](al1s-deployment/README.md). Report problems through [GitHub Issues](https://github.com/KizunaAkari/al1s-platform/issues).
