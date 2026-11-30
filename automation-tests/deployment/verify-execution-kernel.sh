#!/bin/sh
set -eu

export AL1S_DATABASE_URL="${AL1S_DATABASE_URL%/*}/al1s_execution_test"
export AL1S_TEST_DATABASE_URL="$AL1S_DATABASE_URL"
test "${AL1S_TEST_S3:-}" = 1

alembic upgrade head
# Rehearse the current release boundary in the disposable database.
alembic downgrade 20261117_0084
alembic upgrade head
alembic upgrade head
alembic check
python -m ruff check .
python -m mypy al1s
python -m pytest -ra tests

suite=/workspace/automation-tests/backend
report=$(mktemp)
trap 'rm -f "$report"' EXIT
python -m pytest -c pyproject.toml -o "pythonpath=$suite" -ra --junitxml="$report" \
    "$suite/tests/integration/test_maa_script_deletion.py" \
    "$suite/tests/contract/test_s3_contract.py"
test -s "$report"
if grep -Eq ' skipped="[1-9][0-9]*"' "$report"; then
    echo "Execution kernel gate has skipped required tests." >&2
    exit 1
fi
