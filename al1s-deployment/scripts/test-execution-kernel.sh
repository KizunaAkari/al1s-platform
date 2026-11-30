#!/usr/bin/env sh
set -eu
script_dir="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
exec sh "$script_dir/../../automation-tests/deployment/run-execution-kernel.sh" "$@"
