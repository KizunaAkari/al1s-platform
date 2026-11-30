import { closeBrowser, extractAccounts, formatReply, reverseSearch, ENGINE_LABELS } from './engine.mjs';
import net from 'node:net';
import { isPrivateIp } from './safe-fetch.mjs';


function safeUrl(value) {
  try {
    const url = new URL(String(value));
    const host = url.hostname.replace(/^\[|\]$/g, '').toLowerCase().replace(/\.$/, '');
    if (!['https:', 'http:'].includes(url.protocol) || url.username || url.password || url.port ||
        host === 'localhost' || host.endsWith('.localhost') || host.endsWith('.local') ||
        (net.isIP(host) && isPrivateIp(host))) return '';
    for (const key of [...url.searchParams.keys()]) {
      if (/token|secret|signature|authorization|rkey/i.test(key)) url.searchParams.delete(key);
    }
    return url.href.slice(0, 2048);
  } catch { return ''; }
}

function clean(value, limit = 120) {
  return String(value ?? '').replace(/[\x00-\x1f\x7f]+/g, ' ').trim().slice(0, limit);
}

function reason(error) {
  const message = String(error?.message ?? '');
  if (/CAPTCHA|验证/i.test(message)) return '需要服务商验证';
  if (error?.code === 'UPLOAD_INPUT_NOT_FOUND') return '未找到图片上传入口';
  if (/QUEUED|排队/i.test(error?.code || message)) return '服务商排队中';
  if (/\b413\b/.test(message)) return '图片超出服务商限制';
  if (error?.code === 'RATE_LIMITED' || /\b429\b/.test(message)) return '服务商限流';
  const status = message.match(/HTTP\s+([1-5]\d{2})/)?.[1];
  if (status) return `服务商返回 HTTP ${status}`;
  if (/timeout|timed out|超时/i.test(message)) return '请求超时';
  if (/browser|浏览器/i.test(message)) return '浏览器启动失败';
  if (/connect|network|proxy|fetch|连不上|连接/i.test(message)) return '连接失败';
  return '请求失败';
}

function diagnostic(error) {
  const message = String(error?.message ?? '');
  const name = String(error?.name ?? 'Error');
  const code = String(error?.code ?? error?.cause?.code ?? '');
  const status = message.match(/(?:HTTP\s*|[（(])([1-5]\d{2})/i)?.[1];
  const frame = String(error?.stack ?? '').match(/(?:runner|engine|safe-fetch)\.mjs:\d{1,5}:\d{1,5}/)?.[0];
  const readable = /^(?:Cannot read properties of (?:undefined|null) \(reading '[A-Za-z_$][A-Za-z0-9_$]{0,39}'\)|[A-Za-z_$][A-Za-z0-9_.$]{0,60} is not a function|fetch failed|Invalid URL|The operation was aborted|Unexpected end of JSON input)$/;
  return {
    exception: /^[A-Za-z][A-Za-z0-9]{0,39}$/.test(name) ? name : 'Error',
    ...(readable.test(message) ? { message } : {}),
    ...(code && /^[A-Za-z][A-Za-z0-9_]{0,39}$/.test(code) ? { code } : {}),
    ...(/^(invalid_input|input_too_large|unsupported_proxy)$/.test(message) ? { code: message } : {}),
    ...(status ? { status: Number(status) } : {}),
    ...(frame ? { frame } : {}),
  };
}

async function main(input) {
  const engines = Object.keys(ENGINE_LABELS).filter(name => input.engines?.includes(name));
  const bytes = Buffer.from(String(input.image ?? ''), 'base64');
  if (!engines.length || !bytes.length || bytes.length > 8 * 1024 * 1024 ||
      !['image/png', 'image/jpeg', 'image/webp'].includes(input.mime_type)) throw new Error('invalid_input');
  const proxy = process.env.HTTPS_PROXY || process.env.HTTP_PROXY || '';
  if (proxy) {
    const parsed = new URL(proxy);
    if (parsed.username || parsed.password || !['http:', 'https:', 'socks5:'].includes(parsed.protocol)) {
      throw new Error('unsupported_proxy');
    }
  }
  const maximum = Math.max(1, Math.min(10, Number(input.max_results) || 3));
  const result = await reverseSearch(bytes, input.mime_type, { engines, timeoutMs: 45000, proxy });
  const candidates = result.candidates.map(row => ({ ...row,
    title: clean(row.title, 160), snippet: clean(row.snippet, 600),
    sourceUrl: safeUrl(row.sourceUrl), url: safeUrl(row.url), authorUrl: safeUrl(row.authorUrl),
    links: Array.isArray(row.links) ? row.links.map(safeUrl).filter(Boolean) : [],
  }));
  const failures = result.failures.map(failure => {
    const error = new Error(String(failure.reason ?? ''));
    return { engine: failure.engine, reason: failure.reason === '空结果' ? '空结果' : reason(error),
      ...diagnostic(error) };
  });
  const selected = extractAccounts(candidates, { max: maximum, strictNames: input.strict_consensus !== false });
  const text = formatReply({ accounts: selected, candidates, enginesUsed: result.enginesUsed, failures });
  const accounts = selected.map(row => ({ platform: row.platform, handle: row.handle,
    name: row.authorName || '', url: row.url, engine: row.evidence?.engine || '',
    confidence: row.confidence, evidence: { source_url: safeUrl(row.evidence?.sourceUrl),
      title: clean(row.evidence?.title), similarity: Number.isFinite(row.evidence?.similarity) ? row.evidence.similarity : null } }));
  const seen = new Set();
  const sources = candidates.map(row => ({ title: row.title, url: row.sourceUrl || row.url,
    engine: row.engine, similarity: Number.isFinite(row.similarity) ? row.similarity : null }))
    .filter(row => row.url && !seen.has(row.url) && seen.add(row.url)).slice(0, maximum);
  return { text, accounts, sources, failures, completed: result.enginesUsed };
}

let input = '';
try {
  for await (const chunk of process.stdin) {
    input += chunk;
    if (input.length > 12 * 1024 * 1024) throw new Error('input_too_large');
  }
  const result = await main(JSON.parse(input));
  await closeBrowser();
  process.stdout.write(JSON.stringify(result), () => process.exit(0));
} catch (error) {
  await closeBrowser();
  process.stdout.write(JSON.stringify({ error: 'search_unavailable', diagnostic: diagnostic(error) }), () => process.exit(1));
}
