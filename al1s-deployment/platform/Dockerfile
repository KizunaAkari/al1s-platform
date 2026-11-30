ARG NODE_IMAGE=m.daocloud.io/docker.io/library/node:24-alpine@sha256:a0b9bf06e4e6193cf7a0f58816cc935ff8c2a908f81e6f1a95432d679c54fbfd
ARG PYTHON_IMAGE=m.daocloud.io/docker.io/library/python:3.12-slim-bookworm@sha256:d50fb7611f86d04a3b0471b46d7557818d88983fc3136726336b2a4c657aa30b
ARG RUST_IMAGE=docker.io/library/rust:1.100.0-bookworm
ARG RUST_RUNTIME_IMAGE=docker.io/library/debian:bookworm-slim
ARG CARGO_CHEF_VERSION=0.1.78
FROM ${NODE_IMAGE} AS frontend-build
WORKDIR /frontend
COPY al1s-frontend/package.json al1s-frontend/package-lock.json ./
RUN npm ci
COPY al1s-frontend/ ./
RUN npm run build

FROM ${RUST_IMAGE} AS rust-chef
ARG CARGO_CHEF_VERSION
WORKDIR /build
RUN cargo install --locked cargo-chef --version "${CARGO_CHEF_VERSION}"

FROM rust-chef AS rust-plan
COPY backend/al1s-backend/Cargo.toml backend/al1s-backend/Cargo.lock ./
COPY backend/al1s-backend/crates/ ./crates/
RUN cargo chef prepare --recipe-path recipe.json

FROM rust-chef AS rust-build
COPY --from=rust-plan /build/recipe.json ./recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY backend/al1s-backend/Cargo.toml backend/al1s-backend/Cargo.lock ./
COPY backend/al1s-backend/crates/ ./crates/
RUN cargo build --release --locked --bin al1s

FROM scratch AS rust-artifacts
COPY --from=rust-build /build/target/release/al1s /usr/local/bin/al1s
COPY --from=frontend-build /frontend/dist/ /app/frontend/

FROM ${PYTHON_IMAGE} AS opencc-native
RUN printf '%s\n' 'OpenCC==1.4.2 --hash=sha256:d90a8b76ea5d1f425a4f2eb16114cb33abd29a73c6a4ec367361c61b1c059a10' > /tmp/opencc.lock \
    && python -m pip install --no-cache-dir --no-deps --only-binary=:all: --require-hashes --target /tmp/opencc -r /tmp/opencc.lock \
    && mkdir -p /opt/al1s-opencc/bin /opt/al1s-opencc/share \
    && install -m 0755 /tmp/opencc/opencc/clib/bin/opencc /opt/al1s-opencc/bin/opencc \
    && cp -a /tmp/opencc/opencc/clib/share/opencc /opt/al1s-opencc/share/ \
    && cp -a /tmp/opencc/opencc-1.4.2.dist-info/licenses /opt/al1s-opencc/

FROM ${RUST_RUNTIME_IMAGE} AS rust-runtime
WORKDIR /app
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 al1s \
    && install -d -o al1s -g al1s /var/lib/al1s-logs
ENV AL1S_FRONTEND_DIRECTORY=/app/frontend
COPY --from=rust-artifacts /usr/local/bin/al1s /usr/local/bin/al1s
COPY --from=rust-artifacts /app/frontend/ /app/frontend/
COPY backend/al1s-backend/al1s/lineup/assets/ /app/al1s/lineup/assets/
COPY --from=opencc-native /opt/al1s-opencc /opt/al1s-opencc
COPY backend/al1s-backend/crates/al1s/data/UNICODE-LICENSE.txt /usr/share/doc/al1s/UNICODE-LICENSE.txt
USER 10001
EXPOSE 8000/tcp 15144/udp
HEALTHCHECK --interval=10s --timeout=5s --start-period=30s --retries=3 CMD ["/usr/local/bin/al1s", "healthcheck"]
CMD ["/usr/local/bin/al1s", "serve"]

FROM ${PYTHON_IMAGE} AS python-platform
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 PIP_DISABLE_PIP_VERSION_CHECK=1
WORKDIR /app
COPY backend/al1s-backend/requirements.lock ./
RUN python -m pip install --no-cache-dir -r requirements.lock
COPY backend/al1s-backend/al1s ./al1s
COPY backend/al1s-backend/alembic.ini ./
COPY backend/al1s-backend/migrations ./migrations

FROM python-platform AS migration
COPY al1s-deployment/scripts/rotate-platform-master-key.py /app/maintenance/rotate-platform-master-key.py
RUN useradd --create-home --uid 10001 al1s
USER al1s
CMD ["alembic", "upgrade", "head"]

FROM python-platform AS runtime
ENV AL1S_FRONTEND_DIRECTORY=/app/frontend
RUN python -m pip install --no-cache-dir supervisor==4.3.0
COPY --from=frontend-build /frontend/dist ./frontend
COPY al1s-deployment/platform/supervisord.conf /etc/al1s/supervisord.conf
COPY al1s-deployment/platform/healthcheck.py /app/healthcheck.py
RUN useradd --create-home --uid 10001 al1s && mkdir /run/al1s && chown al1s:al1s /run/al1s
USER al1s
EXPOSE 8000
HEALTHCHECK --interval=10s --timeout=10s --start-period=30s --retries=3 CMD ["python", "/app/healthcheck.py"]
CMD ["supervisord", "-c", "/etc/al1s/supervisord.conf"]
