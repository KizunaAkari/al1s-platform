#!/usr/bin/env sh
set -eu

command_name="${1:-start}"
deployment_root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
workspace_root="$(dirname "$deployment_root")"
manifest="$deployment_root/compose/compose.runtime.yaml"

compose() {
  docker compose -p al1s-platform -f "$manifest" \
    --env-file "$deployment_root/.env" \
    --env-file "$deployment_root/.env.tls" \
    --env-file "$deployment_root/packages/linux/platform-host-manager.env" \
    --env-file "$deployment_root/platform.env" \
    --env-file "$deployment_root/component-images.env" \
    --env-file "$deployment_root/.env.consolidation" \
    --env-file "$deployment_root/.env.component-host" "$@"
}

running_names() {
  docker ps --filter label=com.docker.compose.project=al1s-platform --format '{{.Names}}'
}

assert_rust_topology() {
  for name in $1; do
    case "$name" in
      al1s-platform-app)
        command=$(docker inspect --format '{{json .Config.Cmd}}' "$name")
        if [ "$command" != '["/usr/local/bin/al1s","serve"]' ]; then
          echo 'The pre-cut app is still running. Use the coordinated cutover procedure.' >&2
          exit 1
        fi
        ;;
      al1s-platform-db|al1s-platform-mqtt|al1s-platform-storage|al1s-platform-gateway|al1s-platform-ops) ;;
      *)
        echo 'Other platform containers are running. Use the coordinated cutover or recovery procedure.' >&2
        exit 1
        ;;
    esac
  done
}

assert_quiescent() {
  operations="$deployment_root/packages/components/runtime/state/operations"
  if [ ! -d "$operations" ]; then
    echo 'Cannot verify component operation state.' >&2
    exit 1
  fi
  python3 -I -c '
import json
import sys
from pathlib import Path
for path in Path(sys.argv[1]).glob("*.json"):
    if json.loads(path.read_text(encoding="utf-8"))["state"] not in {"succeeded", "failed_safe"}:
        sys.exit("Reconcile the unresolved component operation before continuing.")
' "$operations"
}

start() {
  running=$(running_names)
  assert_rust_topology "$running"
  assert_quiescent
  compose up -d --no-build --no-deps --pull never --wait --wait-timeout 180 \
    postgres mosquitto storage backend tls-gateway ops
}

stop() {
  running=$(running_names)
  assert_rust_topology "$running"
  assert_quiescent
  compose stop postgres mosquitto storage backend tls-gateway ops
}

case "$command_name" in
  start|start-tls) start ;;
  stop|stop-tls) stop ;;
  restart|restart-tls) stop; start ;;
  status) compose ps -a ;;
  logs) compose logs --tail 200 -f ;;
  config|config-tls) compose --profile tools config --quiet ;;
  migrate)
    running=$(running_names)
    assert_rust_topology "$running"
    assert_quiescent
    for name in $running; do
      if [ "$name" = 'al1s-platform-app' ]; then
        echo 'Stop the app before the explicit Alembic job.' >&2
        exit 1
      fi
    done
    compose --profile tools run --rm --no-deps --pull never migrate
    ;;
  test)
    docker build --target test -t al1s-next-backend-test "$workspace_root/backend/al1s-backend"
    docker run --rm al1s-next-backend-test
    docker build --target test -t al1s-next-frontend-test "$workspace_root/al1s-frontend"
    docker run --rm al1s-next-frontend-test
    ;;
  kernel-test|execution-test) "$deployment_root/scripts/test-platform-kernel.sh" ;;
  *)
    echo "Usage: $0 {start|start-tls|stop|stop-tls|restart|restart-tls|status|logs|config|config-tls|migrate|test|kernel-test|execution-test}" >&2
    exit 2
    ;;
esac
