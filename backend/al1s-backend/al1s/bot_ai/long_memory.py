"""QQ's platform-owned memU store and local Chinese embedding model."""

import asyncio
from contextlib import contextmanager
from hashlib import sha256
from threading import Lock

import numpy as np
import onnxruntime as ort
from memu.app.service import MemoryService
from pydantic import BaseModel
from sqlmodel import Session
from tokenizers import Tokenizer


class _Owner(BaseModel):
    service_id: str
    bot_id: str
    scope_kind: str
    target_id: str
    sender_id: str


def _owner(item):
    source = item.source
    return _Owner(service_id=str(item.service_id), bot_id=item.self_id, scope_kind=source.scope_kind,
                  target_id=source.target_id, sender_id=source.sender_id).model_dump()


class _LocalMemU(MemoryService):
    def __init__(self, root, model):
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.tokens = Tokenizer.from_file(str(model / 'tokenizer.json'))
        self.tokens.enable_padding()
        self.tokens.enable_truncation(max_length=256)
        options = ort.SessionOptions()
        options.intra_op_num_threads = 2
        self.onnx = ort.InferenceSession(str(model / 'model_quantized.onnx'), options,
                                         providers=['CPUExecutionProvider'])
        super().__init__(user_config={'model': _Owner},
                         database_config={'metadata_store': {
                             'provider': 'sqlite', 'dsn': 'sqlite:///' + str(root / 'memory.sqlite3')}},
                         progressive_retrieve_config={'file': {'top_k': 4}, 'resource': {'enabled': False}})

    def _get_embedding_client(self, profile=None):
        return self

    async def embed(self, inputs):
        tokens = self.tokens.encode_batch(inputs)
        feed = {key: np.asarray([getattr(t, field) for t in tokens], dtype=np.int64)
                for key, field in (('input_ids', 'ids'), ('attention_mask', 'attention_mask'),
                                   ('token_type_ids', 'type_ids'))}
        vectors = self.onnx.run(None, feed)[0][:, 0, :]
        return (vectors / np.linalg.norm(vectors, axis=1, keepdims=True)).tolist(), None


class ConversationMemory:
    def __init__(self, root, model):
        self.root, self.model = root, model
        self._lock = Lock()
        self._store = None

    @contextmanager
    def _access(self, write=False):
        with self._lock:
            if self._store is None:
                self._store = _LocalMemU(self.root, self.model)
            store = self._store
            db = store.database
            try:
                if not write:
                    yield store
                    return
                # memU 0.10 repositories share this instance but commit each file/segment separately.
                manager = db._sessions
                with manager.engine.connect() as connection:
                    connection.exec_driver_sql('BEGIN IMMEDIATE')
                    manager.session = lambda: Session(connection, expire_on_commit=False,
                                                      join_transaction_mode='rollback_only')
                    try:
                        yield store
                        connection.commit()
                    finally:
                        del manager.session
            finally:
                db.recall_files.clear()
                db.segments.clear()

    def recall(self, item, text):
        with self._access() as store:
            result = asyncio.run(store.progressive_retrieve(text, where=_owner(item)))
            return [(f['name'], f['content']) for f in result['files']]

    def change(self, item, text, *, key=None, previous=None):
        owner = _owner(item)
        fact = ' '.join(text.split())
        if fact and (len(fact) > 240 or fact.startswith('#')):
            return '记忆内容须为 1 至 240 字的普通文本。'
        with self._access(write=True) as store:
            db = store.database
            if key is not None:
                matches = db.recall_file_repo.list_recall_files({**owner, 'name': key})
                if not matches:
                    return '当前会话中没有这条个人记忆。'
                old = next(iter(matches.values()))
                if previous is not None and old.content != previous:
                    return '记忆内容已变更。'
                if not fact:
                    db.recall_file_segment_repo.clear_segments({**owner, 'recall_file_id': old.id})
                    db.recall_file_repo.clear_recall_files({**owner, 'id': old.id})
                    return '已忘记这条长期记忆。'
            else:
                if not fact:
                    return '用法：记住 内容'
                duplicate = db.recall_file_repo.list_recall_files({**owner, 'content': fact})
                if duplicate:
                    return '已记住。编号 ' + next(iter(duplicate.values())).name
                # Bound the per-speaker scan performed by memU's SQLite vector backend.
                _, more = db.recall_file_repo.list_recall_files_page(owner, after=None, limit=127)
                if more is not None:
                    return '当前会话的个人记忆已满（128 条），请先用「忘记记忆 编号」腾出位置。'
                key = sha256(item.source.message_id.encode()).hexdigest()[:16]
            asyncio.run(store.commit_results(user=owner, recall_files=[{
                'name': key, 'track': 'memory', 'description': 'QQ 消息 ' + item.source.message_id,
                'content': fact}]))
            return '已记住。编号 ' + key

    def command(self, item, name, arg):
        if name == '我的记忆':
            if arg and (not arg.isascii() or not arg.isdecimal() or len(arg) > 2):
                return '用法：我的记忆 [页码]'
            page = int(arg or 1)
            if not 1 <= page <= 16:
                return '页码范围为 1 至 16。'
            with self._access() as store:
                rows, more = store.database.recall_file_repo.list_recall_files_page(
                    _owner(item), after=None, limit=page * 8)
            lines = [f'{r.name}　{r.content}' for r in rows[(page-1)*8:]]
            if more:
                lines.append(f'下一页：我的记忆 {page+1}')
            return '\n'.join(lines) if lines else '这一页没有长期记忆。'
        if name == '记住':
            return self.change(item, arg)
        key, _, fact = arg.partition(' ')
        if len(key) != 16 or any(c not in '0123456789abcdef' for c in key):
            return '请从「我的记忆」复制编号。'
        if name == '更正记忆' and fact.strip():
            return self.change(item, fact, key=key)
        if name == '忘记记忆' and not fact:
            return self.change(item, '', key=key)
        return '用法：更正记忆 编号 新内容，或 忘记记忆 编号'
