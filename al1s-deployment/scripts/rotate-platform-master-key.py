"""One-time, transactional rotation of platform-encrypted database fields.

Run inside the pinned migration image. A dry run rolls back all updates.
The ops rotation command supplies the locked activation paths for an apply.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
from uuid import UUID

import psycopg
from al1s.components.host.rotation_keys import BOT_KEY, KEY, activate_key, key_line, replace_key
from al1s.secrets.security import FernetSecretCipher
from psycopg import sql

# All identifiers are fixed application schema, never supplied by the caller.
ENCRYPTED_FIELDS = (
    ("encrypted_secrets", "ciphertext", True),
    ("information_message_reviews", "body_cipher", False),
    ("interactive_sessions", "ciphertext", False),
)


def candidate_key(path: Path) -> str:
    return key_line(path.read_bytes())[1]


def require_ops_lock(path: Path) -> None:
    import fcntl

    if path.name != "maintenance.lock" or not path.is_file():
        raise RuntimeError("registered operations maintenance lock is required")
    with path.open("rb") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
        raise RuntimeError("operations maintenance lock is not held")


def fence_writers(conn: psycopg.Connection[object]) -> None:
    if conn.execute(
        "SELECT pg_try_advisory_lock(hashtextextended('al1s-platform-key-rotation',0))"
    ).fetchone() != (True,):
        raise RuntimeError("platform encryption writer is still active")
    conn.execute(
        "LOCK TABLE encrypted_secrets, information_message_reviews, interactive_sessions "
        "IN SHARE ROW EXCLUSIVE MODE NOWAIT"
    )


def rows_with_key(
    conn: psycopg.Connection[object], table: str, column: str,
) -> list[tuple[str, str]]:
    query = sql.SQL("SELECT {}, key_id FROM {} WHERE {} IS NOT NULL").format(
        sql.Identifier(column), sql.Identifier(table), sql.Identifier(column),
    )
    return conn.execute(query).fetchall()


def stored_keys(conn: psycopg.Connection[object]) -> set[str | None]:
    return {key_id for (key_id,) in conn.execute(
        "SELECT key_id FROM encrypted_secrets WHERE ciphertext IS NOT NULL "
        "UNION SELECT key_id FROM information_message_reviews WHERE body_cipher IS NOT NULL "
        "UNION SELECT key_id FROM interactive_sessions WHERE ciphertext IS NOT NULL"
    )}


def apply_rotation(
    conn: psycopg.Connection[object], active: Path, candidate: Path, lock: Path,
    bot_envs: tuple[tuple[Path, Path], ...] = (),
) -> tuple[str, list[int]]:
    require_ops_lock(lock)
    old_value = key_line(active.read_bytes())[1]
    new_value = key_line(candidate.read_bytes())[1]
    changes = activation_changes(active, candidate, bot_envs, old_value, new_value)
    old, new = FernetSecretCipher(old_value), FernetSecretCipher(new_value)
    fence_writers(conn)
    key_ids = stored_keys(conn)
    if old_value == new_value or key_ids == {new.key_id}:
        counts = []
        for table, column, _ in ENCRYPTED_FIELDS:
            table_rows = rows_with_key(conn, table, column)
            for ciphertext, key_id in table_rows:
                new.decrypt(ciphertext, key_id)
            counts.append(len(table_rows))
        mode = "already_active" if all(before == after for _, before, after in changes) else "recovered_activation"
    elif key_ids <= {old.key_id}:
        mode = "applied"
        counts = [rotate_field(conn, table, column, updated, old, new)
                  for table, column, updated in ENCRYPTED_FIELDS]
    else:
        raise RuntimeError("database contains unexpected platform encryption keys")
    # The session-level fence stays held through commit and atomic key activation.
    require_ops_lock(lock)
    for path, original, _ in changes:
        if path.read_bytes() != original:
            raise RuntimeError("activation target changed")
    conn.commit()
    for path, original, replacement in changes:
        require_ops_lock(lock)
        if original != replacement:
            activate_key(path, original, replacement)
    return mode, counts


def activation_changes(
    active: Path, candidate: Path, bot_envs: tuple[tuple[Path, Path], ...],
    old_value: str, new_value: str,
) -> list[tuple[Path, bytes, bytes]]:
    if len(bot_envs) > 2:
        raise ValueError("too many Bot activation files")
    sources = dict(bot_envs)
    if len(sources) != len(bot_envs):
        raise ValueError("duplicate Bot activation file")
    active_bot_candidate = sources.pop(active, None)
    if active_bot_candidate is not None and active_bot_candidate != candidate:
        raise ValueError("conflicting activation files")
    changes = []
    # Finish the Bot keys before replacing the platform key, except when
    # both assignments live in the same file and can be replaced together.
    for path, staged in (*sources.items(), (active, candidate)):
        original = path.read_bytes()
        replacement = staged.read_bytes()
        expected = original
        if path == active:
            if key_line(original)[1] != old_value:
                raise RuntimeError("platform key changed during activation setup")
            expected = replace_key(expected, new_value)
        if path in sources or active_bot_candidate is not None and path == active:
            if key_line(original, BOT_KEY)[1] not in {old_value, new_value}:
                raise RuntimeError("Bot key differs from the registered rotation")
            expected = replace_key(expected, new_value, BOT_KEY)
        if expected != replacement:
            raise ValueError("activation may change only registered master key assignments")
        changes.append((path, original, replacement))
    return changes


def rotate_field(
    conn: psycopg.Connection[object], table: str, column: str, has_updated_at: bool,
    old: FernetSecretCipher, new: FernetSecretCipher,
) -> int:
    select_query = sql.SQL(
        "SELECT id, {}, key_id FROM {} WHERE {} IS NOT NULL FOR UPDATE"
    ).format(sql.Identifier(column), sql.Identifier(table), sql.Identifier(column))
    rows = conn.execute(select_query).fetchall()
    if not rows:
        return 0

    ids: list[UUID] = []
    ciphertexts: list[str] = []
    for row_id, ciphertext, key_id in rows:
        plaintext = old.decrypt(ciphertext, key_id)
        replacement = new.encrypt(plaintext)
        if new.decrypt(replacement, new.key_id) != plaintext:
            raise RuntimeError("rotated secret failed round-trip verification")
        ids.append(row_id)
        ciphertexts.append(replacement)

    updated_at = sql.SQL(", updated_at = now()") if has_updated_at else sql.SQL("")
    update_query = sql.SQL(
        "UPDATE {} AS t SET {} = v.ciphertext, key_id = %s, "
        "row_version = t.row_version + 1{} "
        "FROM unnest(%s::uuid[], %s::text[]) AS v(id, ciphertext) "
        "WHERE t.id = v.id AND t.key_id = %s RETURNING t.id"
    ).format(sql.Identifier(table), sql.Identifier(column), updated_at)
    updated = conn.execute(update_query, (new.key_id, ids, ciphertexts, old.key_id)).fetchall()
    if len(updated) != len(ids):
        raise RuntimeError("a protected row changed during rotation")

    check_query = sql.SQL(
        "SELECT {}, key_id FROM {} WHERE id = ANY(%s::uuid[])"
    ).format(sql.Identifier(column), sql.Identifier(table))
    verified = conn.execute(check_query, (ids,)).fetchall()
    if len(verified) != len(ids):
        raise RuntimeError("rotated row count changed during verification")
    for ciphertext, key_id in verified:
        new.decrypt(ciphertext, key_id)
    return len(ids)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--active-env", type=Path)
    parser.add_argument("--maintenance-lock", type=Path)
    parser.add_argument("--bot-env", type=Path, nargs=2, action="append", default=[])
    arguments = parser.parse_args()

    if arguments.apply and (arguments.active_env is None or arguments.maintenance_lock is None):
        parser.error("--apply requires the ops-managed activation paths")
    if arguments.bot_env and not arguments.apply:
        parser.error("--bot-env requires coordinated apply")
    database_url = os.environ["AL1S_DATABASE_URL"].replace(
        "postgresql+psycopg://", "postgresql://", 1,
    )
    with psycopg.connect(database_url) as conn:
        if arguments.apply:
            mode, counts = apply_rotation(
                conn, arguments.active_env, arguments.candidate, arguments.maintenance_lock,
                tuple(tuple(pair) for pair in arguments.bot_env),
            )
        else:
            old_value = candidate_key(arguments.active_env) if arguments.active_env else os.environ[KEY]
            new_value = candidate_key(arguments.candidate)
            if old_value == new_value:
                raise ValueError("candidate master key matches current key")
            old, new = FernetSecretCipher(old_value), FernetSecretCipher(new_value)
            counts = [rotate_field(conn, table, column, updated, old, new)
                      for table, column, updated in ENCRYPTED_FIELDS]
            conn.rollback()
            mode = "rolled_back_check"
    print("mode=" + mode)
    print("encrypted_rows=" + ",".join(map(str, counts)))


if __name__ == "__main__":
    main()
