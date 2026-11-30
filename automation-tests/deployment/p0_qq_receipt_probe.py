"""Drive the installed QQ worker and Rust notifier against a private OneBot receiver."""

import asyncio
from datetime import UTC, datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import sys
from threading import Thread
from uuid import UUID

from sqlalchemy import select

from al1s.adapters.postgres.meme_models import MemeReceiptRow, MemeSendGateRow
from al1s.adapters.s3.blob_store import S3BlobStore
from al1s.app.config import Settings
from al1s.app.meme_services import meme_services
from al1s.infrastructure.database import create_database_engine, create_session_factory
from al1s.meme_workshop.onebot import OneBotClient, parse_event
from al1s.meme_workshop.qq_worker import QqWorker
from al1s.meme_workshop.runtime_main import RuntimeSettings
from al1s.secrets.security import FernetSecretCipher

RECORDS = Path("/tmp/p0-onebot-notifications.jsonl")


class OneBotReceiver(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.headers.get("Authorization") != "Bearer p0-qq-fixture-bearer":
            self.send_error(401)
            return
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.record((self.path, payload))
        first = payload["message"][0]
        if first["type"] == "reply":
            receipts = {"101": {"message_id": 501}, "102": {"message_id": "502"}, "103": {}}
            result = receipts[first["data"]["id"]]
        elif self.path == "/send_group_msg":
            result = {"message_id": 601}
        elif payload["user_id"] == 10003:
            result = {"message_id": "602"}
        else:
            result = {}
        body = json.dumps({"status": "ok", "retcode": 0, "data": result}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def event(kind, message_id, user):
    return {
        "post_type": "message", "message_type": kind, "message_id": message_id,
        "self_id": 10001, "user_id": user, "group_id": 12345678,
        "message": [{"type": "text", "data": {"text": "表情列表"}}],
    }


async def check(service, replay_only):
    runtime = RuntimeSettings()
    settings = Settings(_env_file=None, environment="development", database_url=runtime.database_url,
                        s3_endpoint_url=runtime.s3_endpoint_url, s3_bucket=runtime.s3_bucket,
                        s3_access_key=runtime.s3_access_key, s3_secret_key=runtime.s3_secret_key)
    engine = create_database_engine(settings)
    sessions = create_session_factory(engine)
    objects = S3BlobStore(settings)
    messages = []
    try:
        workshop = meme_services(sessions, objects)
        cipher = FernetSecretCipher(runtime.master_key.get_secret_value())
        connection, = workshop.repository.qq_connections()
        assert connection.service_id == service
        assert connection.base_url == "http://fixture-qq:3102"
        token = cipher.decrypt(connection.secret_ciphertext, connection.secret_key_id)
        assert token == "p0-qq-fixture-bearer"
        worker = QqWorker(workshop, cipher)
        client = OneBotClient(connection.base_url, token)

        async def handle(raw):
            with sessions() as session:
                available = session.get(MemeSendGateRow, "qq").available_at
            delay = (available - datetime.now(UTC)).total_seconds()
            assert delay <= 15, f"QQ send gate unavailable for {delay:.2f}s"
            if delay > 0:
                await asyncio.sleep(delay + 0.05)
            message = parse_event(raw, set())
            assert message is not None
            return await worker.handle(connection, client, message)

        with ThreadingHTTPServer(("0.0.0.0", 3102), OneBotReceiver) as receiver:
            receiver.record = messages.append
            thread = Thread(target=receiver.serve_forever, daemon=True)
            thread.start()
            try:
                unknown = event("private", 103, 10004)
                if replay_only:
                    assert await handle(unknown) == {"status": "failed", "code": "meme_claim_unavailable"}
                    assert messages == []
                else:
                    assert await handle(event("group", 101, 10003)) == {"status": "success", "sent_message_id": "501"}
                    assert await handle(event("private", 102, 10003)) == {"status": "success", "sent_message_id": "502"}
                    assert await handle(unknown) == {"status": "unknown", "code": "meme_send_unconfirmed"}
                    actual = []
                    for path, payload in messages:
                        reply, content = payload.pop("message")
                        assert content["type"] == "text" and content["data"]["text"].startswith("可用表情:")
                        assert reply["type"] == "reply"
                        actual.append((path, payload, reply["data"]["id"]))
                    assert actual == [
                        ("/send_group_msg", {"group_id": 12345678}, "101"),
                        ("/send_private_msg", {"user_id": 10003}, "102"),
                        ("/send_private_msg", {"user_id": 10004}, "103"),
                    ]
            finally:
                receiver.shutdown()
                thread.join(timeout=3)
        with sessions() as session:
            receipts = dict(session.execute(select(MemeReceiptRow.source_message_id, MemeReceiptRow.status)
                                            .where(MemeReceiptRow.bot_service_id == service)).all())
        assert receipts == {"101": "sent", "102": "sent", "103": "unknown"}
    finally:
        objects.close()
        engine.dispose()


def serve_notifications():
    def record(message):
        with RECORDS.open("a", encoding="utf-8") as output:
            output.write(json.dumps(message) + "\n")

    with ThreadingHTTPServer(("0.0.0.0", 3102), OneBotReceiver) as receiver:
        receiver.record = record
        RECORDS.touch(exist_ok=False)
        receiver.serve_forever()


if __name__ == "__main__":
    if sys.argv[1] == "serve":
        serve_notifications()
    else:
        asyncio.run(check(UUID(sys.argv[1]), sys.argv[2] == "replay"))
