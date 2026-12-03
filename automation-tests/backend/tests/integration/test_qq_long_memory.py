"""Run inside the QQ release image, with temporary storage and synthetic OneBot events."""

import asyncio
from datetime import UTC, datetime, timedelta
import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from uuid import uuid4

from al1s.bot_ai.contracts import AiEnvelope
from al1s.bot_ai.executor import AiExecutor
from al1s.bot_ai.messages import parse_ai_event
from al1s.bot_ai.settings import AiSettingsRecord


class History:
    def __init__(self):
        self.turns = {}

    def context(self, *scope):
        rows = self.turns.get(scope, [])
        return SimpleNamespace(scope=scope, messages=[m for turn in rows[-9:] for m in turn])

    def append(self, context, request_id, turn, **kwargs):
        self.turns.setdefault(context.scope, []).append(turn)

    def clear(self, *scope):
        self.turns.pop(scope, None)


class Invocation:
    epoch = 'fixture'

    async def blocking(self, function, *args, **kwargs):
        return await asyncio.to_thread(function, *args, **kwargs)

    async def output(self, sequence, parts):
        self.text = parts[0]['text']
        return {'status': 'sent'}


class Provider:
    def __init__(self):
        self.extract = {}
        self.response = '公开回复'

    async def generate(self, system, messages, tools, *, json_output=False):
        if json_output:
            self.source = json.loads(messages[0]['content'])
            return {'text': json.dumps(self.extract)}
        self.input = list(messages)
        return {'text': self.response, 'tool_calls': []}


class QQMemory(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        if not Path('/opt/al1s-memory-model/tokenizer.json').is_file() and not Path('/etc/al1s-qq-supervisord.conf').exists():
            self.skipTest('Requires the QQ runtime image and its local embedding model')
        from al1s.bot_ai.long_memory import ConversationMemory
        self.memory_type = ConversationMemory
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.model = Path('/opt/al1s-memory-model')
        self.store = ConversationMemory(self.root, self.model)
        self.bot, self.profile = uuid4(), uuid4()
        self.provider, self.inv, self.history = Provider(), Invocation(), History()
        self.profiles = {self.profile: SimpleNamespace(provider=self.provider, supports_vision=True)}
        self.executor = AiExecutor(self.profiles, self.history, self.root, memory=self.store)
        self.seq = 0

    def item(self, text, who='23', target='42', scope='qq_group', account='99'):
        self.seq += 1
        return AiEnvelope(service_id=self.bot, request_id=uuid4(), self_id=account, sender_name='测试',
                          parts=[{'type': 'text', 'text': text}], chat_profile_id=self.profile,
                          config_version=1, deadline=datetime.now(UTC)+timedelta(seconds=90),
                          source={'scope_kind': scope, 'target_id': target, 'sender_id': who,
                                  'message_id': str(self.seq)})

    async def send(self, text, **scope):
        result = await self.executor.run(self.item(text, **scope), self.inv)
        self.assertEqual(result, ('completed', None))
        return self.inv.text

    async def test_public_history_and_private_recall(self):
        self.provider.extract = {'fact': '咖啡不加糖', 'quote': '咖啡不加糖', 'replace': 0}
        await self.send('我喝咖啡不加糖')
        self.assertEqual(self.provider.source['本轮发言'], '我喝咖啡不加糖')
        self.provider.extract = {}
        self.provider.response = '拿铁不要加糖。'
        await self.send('帮我点杯拿铁')
        self.assertIn('咖啡不加糖', self.provider.input[-1]['content'][0]['text'])
        await self.send('刚才说了什么？', who='24')
        self.assertIn({'role':'assistant','content':'拿铁不要加糖。'}, self.provider.input[:-1])
        self.assertNotIn('个人记忆候选', json.dumps(self.provider.input, ensure_ascii=False))
        self.assertEqual(self.provider.source['旧事实'], [])
        for kw in ({'who':'24'}, {'target':'43'}, {'account':'100'},
                   {'target':'23','scope':'qq_private'}):
            self.assertEqual(await self.send('我的记忆', **kw), '这一页没有长期记忆。')
        await self.executor.clear_session(self.bot, 'qq_group', '42')
        self.assertEqual(self.history.turns, {})
        self.store._store.database.close()
        self.executor.memory = self.memory_type(self.root, self.model)
        self.profile = uuid4()
        self.profiles[self.profile] = SimpleNamespace(provider=Provider(), supports_vision=True)
        self.assertIn('咖啡不加糖', await self.send('我的记忆'))
        await self.send('我平时爱喝什么？')
        self.assertIn('咖啡不加糖', self.profiles[self.profile].provider.input[-1]['content'][0]['text'])
        self.executor.memory._store.database.close()

    async def test_correction_atomicity_and_forget(self):
        saved = await self.send('记住 周六游泳')
        key = saved.split()[-1]
        self.assertEqual(await self.send('记住 周六游泳'), saved)
        self.assertIn('没有这条', await self.send('忘记记忆 '+key, who='24'))
        repo = self.store._store.database.recall_file_segment_repo
        with patch.object(repo, 'create_segment', side_effect=OSError('fixture')):
            self.assertIn('失败', await self.send(f'更正记忆 {key} 周日爬山'))
        self.assertEqual(await self.send('我的记忆'), key+'　周六游泳')
        self.provider.extract = {'fact':'周日爬山', 'quote':'周日爬山', 'replace':1}
        await self.send('改成周日爬山')
        self.assertEqual(await self.send('我的记忆'), key+'　周日爬山')
        self.assertIn('已忘记', await self.send('忘记记忆 '+key))
        self.assertEqual(await asyncio.to_thread(self.store.recall, self.item('周末'), '周末'), [])
        self.store._store.database.close()

    def test_group_commands_follow_allowlist(self):
        settings = AiSettingsRecord(service_id=self.bot, enabled=True, groups=['42'], smart_reply_groups=['42'],
                                    desired_version=1, applied_version=1)
        event = dict(post_type='message', message_type='group', self_id=99, user_id=23, group_id=42,
                     message_id=1, time=int(datetime.now(UTC).timestamp()),
                     message=[{'type':'text','data':{'text':'我的记忆'}}])
        self.assertFalse(parse_ai_event(event, settings).smart)
        self.assertIsNone(parse_ai_event({**event, 'group_id':43}, settings))


if __name__ == '__main__':
    unittest.main()
