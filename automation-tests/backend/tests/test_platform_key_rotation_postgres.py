"""Compatibility check for the guarded migration utility on a disposable database."""

import importlib.util
import os
from pathlib import Path
from urllib.parse import urlsplit
from uuid import uuid4

import psycopg
import pytest
from psycopg import sql

from al1s.secrets.security import FernetSecretCipher


@pytest.mark.integration
def test_rekey_rejects_live_writer_rolls_back_dry_run_and_recovers_file_activation(tmp_path, monkeypatch):
    script_path = Path(__file__).parents[3] / "al1s-deployment/scripts/rotate-platform-master-key.py"
    spec = importlib.util.spec_from_file_location("rotation_fixture", script_path)
    rotation = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(rotation)
    database = os.environ["AL1S_TEST_DATABASE_URL"].replace("postgresql+psycopg://", "postgresql://", 1)
    origin = urlsplit(database)
    assert origin.hostname == "127.0.0.1" and origin.path == "/al1s_execution_test"
    old_value = "sandbox-only-master-key-previous-0123456789"
    new_value = "sandbox-only-master-key-candidate-9876543210"
    old, new = FernetSecretCipher(old_value), FernetSecretCipher(new_value)
    original = f"# retain comment\nAL1S_NOTIFICATION_MASTER_KEY={old_value}\nOPAQUE_FIXTURE=keep\n".encode()
    active, candidate, lock = [tmp_path / name for name in ("platform.env", "candidate.env", "maintenance.lock")]
    active.write_bytes(original)
    candidate.write_bytes(rotation.replace_key(original, new_value))
    lock.touch()
    bot_envs = []
    bot_initial = {}
    for alias in ("discord", "qq"):
        env = tmp_path / f"{alias}.env"
        staged = tmp_path / f"{alias}-candidate.env"
        bot_initial[env] = f"AL1S_MEME_MASTER_KEY={old_value}\nKEEP={alias}\n".encode()
        env.write_bytes(bot_initial[env])
        staged.write_bytes(rotation.replace_key(bot_initial[env], new_value, rotation.BOT_KEY))
        bot_envs.append((env, staged))
    bot_envs = tuple(bot_envs)
    # The ops file lock is tested independently. Exercise PostgreSQL fencing and data here.
    checks = []
    monkeypatch.setattr(rotation, "require_ops_lock", checks.append)
    secret, service, review, terminal, device, session = (uuid4() for _ in range(6))
    plaintext = ("notification fixture", "review fixture", "editor fixture")

    def snapshot():
        result = []
        with psycopg.connect(database) as conn:
            for (table, column, _), identity in zip(rotation.ENCRYPTED_FIELDS, (secret, review, session)):
                result.append(conn.execute(sql.SQL(
                    "SELECT {},key_id,row_version FROM {} WHERE id=%s"
                ).format(sql.Identifier(column), sql.Identifier(table)), (identity,)).fetchone())
        return result

    with psycopg.connect(database) as conn:
        conn.execute("INSERT INTO encrypted_secrets(id,purpose,ciphertext,key_id,row_version) VALUES(%s,'rotation-fixture',%s,%s,1)",
                     (secret, old.encrypt(plaintext[0]), old.key_id))
        conn.execute("INSERT INTO bot_services(id,kind,name,enabled,row_version) VALUES(%s,'discord_bridge','rotation-fixture',true,1)", (service,))
        conn.execute("""
            INSERT INTO information_message_reviews(id,service_id,message_id,source_digest,state,body_cipher,key_id,received_at,checked_at,row_version)
            VALUES(%s,%s,'rotation-fixture',%s,'hold',%s,%s,now(),now(),1)
        """, (review, service, "a" * 64, old.encrypt(plaintext[1]), old.key_id))
        conn.execute("""
            INSERT INTO terminals(id,installation_id,terminal_type,display_name,agent_version,service_status,acceptance_status,row_version,name_version)
            VALUES(%s,%s,'linux','rotation-fixture','fixture','offline','accepting',1,0)
        """, (terminal, uuid4()))
        conn.execute("""
            INSERT INTO target_devices(id,display_name,platform,mode,managing_terminal_id,row_version)
            VALUES(%s,'rotation-fixture','android','mounted',%s,1)
        """, (device, terminal))
        conn.execute("""
            INSERT INTO interactive_sessions(id,terminal_id,device_id,request_id,status,created_at,create_deadline,updated_at,
                                        row_version,ciphertext,key_id)
            VALUES(%s,%s,%s,%s,'pending',now(),now()+interval '10 seconds',now(),1,%s,%s)
        """, (session, terminal, device, uuid4(), old.encrypt(plaintext[2]), old.key_id))

    try:
        before = snapshot()
        with psycopg.connect(database) as conn:
            assert [rotation.rotate_field(conn, table, column, updated, old, new)
                    for table, column, updated in rotation.ENCRYPTED_FIELDS] == [1, 1, 1]
            conn.rollback()
        assert snapshot() == before and active.read_bytes() == original

        with psycopg.connect(database) as writer:
            writer.execute("SELECT pg_advisory_lock_shared(hashtextextended('al1s-platform-key-rotation',0))")
            with pytest.raises(RuntimeError, match="writer is still active"), psycopg.connect(database) as conn:
                rotation.apply_rotation(conn, active, candidate, lock)
        assert snapshot() == before

        with psycopg.connect(database) as writer:
            writer.execute("LOCK TABLE encrypted_secrets IN ROW EXCLUSIVE MODE")
            with pytest.raises(psycopg.errors.LockNotAvailable), psycopg.connect(database) as conn:
                rotation.apply_rotation(conn, active, candidate, lock)
        assert snapshot() == before

        activate = rotation.activate_key

        def interrupted(path, before, after):
            if path == bot_envs[1][0]:
                raise RuntimeError("simulated activation interruption")
            activate(path, before, after)

        with monkeypatch.context() as patch:
            patch.setattr(rotation, "activate_key", interrupted)
            with pytest.raises(RuntimeError, match="interruption"), psycopg.connect(database) as conn:
                rotation.apply_rotation(conn, active, candidate, lock, bot_envs)
        after = snapshot()
        assert active.read_bytes() == original
        assert bot_envs[0][0].read_bytes() == bot_envs[0][1].read_bytes()
        assert bot_envs[1][0].read_bytes() == bot_initial[bot_envs[1][0]]
        assert [row[2] for row in after] == [2, 2, 2]
        assert tuple(new.decrypt(row[0], row[1]) for row in after) == plaintext

        with psycopg.connect(database) as conn:
            assert rotation.apply_rotation(conn, active, candidate, lock, bot_envs) == ("recovered_activation", [1, 1, 1])
        assert active.read_bytes() == candidate.read_bytes()
        assert all(path.read_bytes() == staged.read_bytes() for path, staged in bot_envs)
        assert snapshot() == after
        with psycopg.connect(database) as conn:
            assert rotation.apply_rotation(conn, active, candidate, lock, bot_envs) == ("already_active", [1, 1, 1])
        assert snapshot() == after
        assert checks and all(path == lock for path in checks)
    finally:
        with psycopg.connect(database) as conn:
            for table, identity in (
                ("interactive_sessions", session), ("target_devices", device), ("terminals", terminal),
                ("information_message_reviews", review), ("bot_services", service), ("encrypted_secrets", secret),
            ):
                conn.execute(sql.SQL("DELETE FROM {} WHERE id=%s").format(sql.Identifier(table)), (identity,))
