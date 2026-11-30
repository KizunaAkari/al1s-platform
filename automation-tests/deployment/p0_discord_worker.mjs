import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { readFile, stat, writeFile } from 'node:fs/promises';
import { DatabaseSync } from 'node:sqlite';
import { setTimeout as delay } from 'node:timers/promises';
import { PlatformConfigProvider } from '/app/dist/platform-config-provider.js';

const input = JSON.parse(process.env.FIXTURE_DISCORD_INPUT);
const stateDirectory = '/tmp/worker';
const credentialPath = `${stateDirectory}/credential`;
const registrationCodePath = '/tmp/registration-code';
const marker = 'synthetic Discord fixture message';
const statusCodes = [];
const receipts = [];
let failNextMatch = true;

const provider = new PlatformConfigProvider({
  baseUrl: 'https://tls-gateway:8443',
  stateDirectory,
  credentialPath,
  registrationCodePath,
  async fetcher(url, init) {
    if (!url.endsWith('/rule-matches')) return fetch(url, init);
    if (failNextMatch) {
      failNextMatch = false;
      statusCodes.push(503);
      return new Response(null, { status: 503 });
    }
    const response = await fetch(url, init);
    receipts.push({ status: response.status, body: await response.clone().json() });
    statusCodes.push(response.status);
    return response;
  },
});

async function waitFor(predicate, description) {
  const deadline = Date.now() + 12_000;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await delay(50);
  }
  assert.fail(`${description}. Rule match responses: ${JSON.stringify(receipts)}`);
}

await writeFile(registrationCodePath, input.registrationCode, { mode: 0o600 });
const config = await provider.load();
assert.equal(config.discord.applicationId, input.applicationId);
assert.equal(provider.runtimeIdentity()?.service_id, input.serviceId);
assert.equal((await stat(credentialPath)).mode & 0o777, 0o600);
await assert.rejects(readFile(registrationCodePath), { code: 'ENOENT' });
await provider.markApplied();
await provider.reportHealth({ status: 'healthy', diagnostics: { p0_fixture: true } });

const [rule] = await provider.loadForwardRules();
assert.equal(rule.id, input.ruleId);
assert.equal(rule.version, 2);
assert.deepEqual(rule.trigger, { kind: 'contains', text: 'fixture' });
const match = {
  kind: 'rule_match', event_id: randomUUID(), rule_id: rule.id, rule_version: rule.version,
  guild_id: rule.guildId, channel_id: rule.channelId, message_ids: ['12345678901234569'], body: marker,
};
await provider.submitMessage(match);
const queue = new DatabaseSync(`${stateDirectory}/ingress.sqlite`, { readOnly: true });
const row = queue.prepare('SELECT body, blocked, reason_code FROM messages WHERE id = ?');
const stopIngress = provider.startIngress();
try {
  await waitFor(() => statusCodes.length === 1, 'First attempt was not made');
  const pending = row.get(match.event_id);
  assert.equal(pending.blocked, 0);
  assert.equal(Buffer.from(pending.body).includes(marker), false);
  await waitFor(() => statusCodes.length >= 2 && !row.get(match.event_id), 'Retry did not drain the queue');
  assert.deepEqual(statusCodes, [503, 202], JSON.stringify(receipts));
  assert.equal(receipts[0].body.state, 'accepted');
  assert.equal(receipts[0].body.replayed, false);

  const stale = { ...match, event_id: randomUUID(), rule_version: rule.version - 1 };
  await provider.submitMessage(match);
  await provider.submitMessage(stale);
  await waitFor(() => !row.get(match.event_id) && row.get(stale.event_id)?.blocked === 1,
    'Replay did not drain or stale rule was not quarantined');
  assert.deepEqual(statusCodes.slice(2).sort(), [202, 409], JSON.stringify(receipts));
  const replay = receipts.find(receipt => receipt.body.replayed === true);
  assert.equal(replay?.body.id, receipts[0].body.id);
  assert.equal(row.get(stale.event_id).reason_code, 'discord_rule_stale');
} finally {
  stopIngress();
  await provider.close();
  queue.close();
}
