// Search, account extraction and reply formatting from 鱼鱼找鸡 v1.0.0 (MIT).
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { validateFetchUrl } from './safe-fetch.mjs';

export const ENGINE_IDS = ['saucenao', 'lens', 'yandex', 'bing', 'baidu', 'google', 'iqdb', 'tracemoe'];

const UPLOAD_HOSTS = [
  'saucenao.com', 'yandex.com', 'yandex.ru', 'bing.com', 'baidu.com', 'google.com', 'lens.google.com',
  'iqdb.org', 'trace.moe',
  // 搜索类（只在 need-search 的场合用：必应/谷歌/DDG/Brave/Startpage）
  'duckduckgo.com', 'brave.com', 'startpage.com'
];

const BROWSER_UA = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0';



const sleep = (ms) => new Promise((resolve) => { setTimeout(resolve, ms); });

function hostOf(url) {
  try { return new URL(String(url)).hostname.toLowerCase(); } catch { return ''; }
}

function hostAllowed(url) {
  const host = hostOf(url);
  if (!host) return false;
  return UPLOAD_HOSTS.some((allowed) => host === allowed || host.endsWith('.' + allowed));
}

function decodeEntities(s) {
  return String(s ?? '')
    .replace(/&amp;/g, '&').replace(/&lt;/g, '<').replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&nbsp;/g, ' ')
    .replace(/&#(\d+);/g, (_, d) => String.fromCharCode(Number(d)))
    .replace(/&#x([0-9a-f]+);/gi, (_, h) => String.fromCharCode(parseInt(h, 16)));
}

function stripTags(s) {
  return decodeEntities(String(s ?? '').replace(/<[^>]*>/g, ' ')).replace(/\s+/g, ' ').trim();
}

function absUrl(href, base) {
  try { return new URL(decodeEntities(href), base).toString(); } catch { return ''; }
}

function trimText(s, max) {
  const t = String(s ?? '').replace(/\s+/g, ' ').trim();
  return t.length > max ? t.slice(0, max - 1) + '…' : t;
}

const BROWSER_CANDIDATES = [
  '/opt/al1s/chromium/chrome',
  'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
  'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
  'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
  'C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe'
];

let browserState = null;

const BROWSER_PROFILE_DIR = path.join(os.tmpdir(), 'fish-find-profile');

const BROWSER_UA_CHROME = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36';

let browserStarting = null;

function resolveBrowserExe(exe) {
  if (exe && fs.existsSync(exe)) return exe;
  for (const candidate of BROWSER_CANDIDATES) if (fs.existsSync(candidate)) return candidate;
  return '';
}

async function waitForFile(file, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      if (fs.existsSync(file)) {
        const text = fs.readFileSync(file, 'utf8').trim();
        if (text) return text;
      }
    } catch {}
    await sleep(120);
  }
  throw new Error('浏览器没起来（等不到 DevToolsActivePort）');
}

async function startBrowser({ timeoutMs = 25000, exe, headed = false, profileDir = '', proxy = '' } = {}) {
  const exePath = resolveBrowserExe(exe);
  if (!exePath) throw new Error('找不到 Edge/Chrome 可执行文件');
  const userDataDir = profileDir || fs.mkdtempSync(path.join(os.tmpdir(), 'fish-find-browser-'));
  try { fs.mkdirSync(userDataDir, { recursive: true }); } catch {}
  // 上一次留下的 DevToolsActivePort 是过期值，留着会连到死端口
  try { fs.rmSync(path.join(userDataDir, 'DevToolsActivePort'), { force: true }); } catch {}
  const args = [
    ...(headed ? [] : ['--headless=new']),
    '--disable-gpu',
    ...(process.platform === 'linux' ? ['--no-sandbox', '--disable-dev-shm-usage'] : []),
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-extensions',
    '--disable-background-networking',
    '--disable-blink-features=AutomationControlled',
    '--disable-features=Translate,MediaRouter',
    '--lang=zh-CN',
    `--user-agent=${BROWSER_UA_CHROME}`,
    ...(proxy ? [`--proxy-server=${proxy}`] : []),
    '--remote-debugging-port=0',
    `--user-data-dir=${userDataDir}`,
    'about:blank'
  ];
  const proc = spawn(exePath, args, { stdio: 'ignore', windowsHide: true });
  let ws;
  try {
    const portFile = path.join(userDataDir, 'DevToolsActivePort');
    const raw = await waitForFile(portFile, timeoutMs);
    const port = Number(String(raw).split(/\r?\n/)[0]);
    if (!Number.isFinite(port) || port <= 0) throw new Error('DevToolsActivePort 内容异常');
  
    // 拿一个 page target 的 ws 地址
    const deadline = Date.now() + timeoutMs;
    let target = null;
    while (Date.now() < deadline && !target) {
      try {
        const response = await fetch(`http://127.0.0.1:${port}/json/list`, { signal: AbortSignal.timeout(3000) });
        const list = await response.json();
        target = (Array.isArray(list) ? list : []).find((t) => t.type === 'page' && t.webSocketDebuggerUrl) ?? null;
      } catch {}
      if (!target) await sleep(150);
    }
    if (!target) throw new Error('浏览器没有可用的 page target');
  
    ws = new WebSocket(target.webSocketDebuggerUrl);
    const pending = new Map();
    let nextId = 1;
    const opened = new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('CDP 连接超时')), timeoutMs);
      ws.addEventListener('open', () => { clearTimeout(timer); resolve(); });
      ws.addEventListener('error', (event) => { clearTimeout(timer); reject(new Error('CDP 连接失败')); });
    });
    ws.addEventListener('message', (event) => {
      let msg;
      try { msg = JSON.parse(typeof event.data === 'string' ? event.data : String(event.data)); } catch { return; }
      if (!msg?.id) return;
      const entry = pending.get(msg.id);
      if (!entry) return;
      pending.delete(msg.id);
      if (msg.error) entry.reject(new Error(msg.error.message || 'CDP 错误'));
      else entry.resolve(msg.result);
    });
    await opened;
  
    browserState = {
      proc, userDataDir, port, ws, pending, proxy,
      send(method, params = {}) {
        const id = nextId++;
        return new Promise((resolve, reject) => {
          // 页面正在跳转 / 目标进程卡死时，CDP 可能永远不回 —— 没有这个超时，
          // 一条 evaluate 就能把整个任务挂住十几分钟（真实踩过）。
          const timer = setTimeout(() => {
            pending.delete(id);
            reject(new Error(`CDP 超时：${method}`));
          }, 25000);
          pending.set(id, {
            resolve: (value) => { clearTimeout(timer); resolve(value); },
            reject: (error) => { clearTimeout(timer); reject(error); }
          });
          try { ws.send(JSON.stringify({ id, method, params })); }
          catch (error) { clearTimeout(timer); pending.delete(id); reject(error); }
        });
      }
    };
    return browserState;
  } catch (error) {
    try { ws?.close(); } catch {}
    await terminateBrowser(proc);
    throw error;
  }
}
let browserProxyUrl = '';

export function setBrowserProxy(url) { browserProxyUrl = String(url ?? ''); }

async function ensureBrowser(options = {}) {
  // 代理通道是启动参数（--proxy-server），起来之后改不了：换了通道只能重开浏览器。
  const wantProxy = String(options.proxy ?? browserProxyUrl ?? '');
  if (browserState) {
    if (String(browserState.proxy ?? '') === wantProxy) return browserState;
    await closeBrowser();
  }
  if (!browserStarting) {
    browserStarting = startBrowser({ ...options, proxy: wantProxy, profileDir: BROWSER_PROFILE_DIR })
      .finally(() => { browserStarting = null; });
  }
  return browserStarting;
}

async function terminateBrowser(proc) {
  if (proc.exitCode !== null || proc.signalCode !== null) return;
  if (process.platform === 'win32') {
    const { spawnSync } = await import('node:child_process');
    spawnSync('taskkill', ['/PID', String(proc.pid), '/T', '/F'], { stdio: 'ignore', windowsHide: true });
    return;
  }
  await new Promise(resolve => {
    const timer = setTimeout(() => { try { proc.kill('SIGKILL'); } catch {} resolve(); }, 1500);
    proc.once('exit', () => { clearTimeout(timer); resolve(); });
    try { proc.kill('SIGTERM'); } catch { clearTimeout(timer); resolve(); }
  });
}

export async function closeBrowser() {
  const state = browserState;
  browserState = null;
  if (!state) return;
  try { state.ws.close(); } catch {}
  await terminateBrowser(state.proc);
}

export async function browserFileUploadHtml({ startUrl, filePath, fileSelector = 'input[type=file]', timeoutMs = 30000, settleMs = 4000, prepareExpression = '', submitExpression = '', waitForExpression = '', extractExpression = '', exe } = {}) {
  if (!hostAllowed(startUrl)) throw new Error(`域名不在白名单：${hostOf(startUrl)}`);
  if (!filePath || !fs.existsSync(filePath)) throw new Error('上传用的临时图片不存在');
  const state = await ensureBrowser({ timeoutMs, exe });
  await state.send('Page.enable');
  await state.send('DOM.enable');
  const loaded = new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), Math.min(timeoutMs, 25000));
    const onMessage = (event) => {
      let msg;
      try { msg = JSON.parse(String(event.data)); } catch { return; }
      if (msg?.method === 'Page.loadEventFired') { clearTimeout(timer); resolve(true); }
    };
    state.ws.addEventListener('message', onMessage);
    setTimeout(() => state.ws.removeEventListener('message', onMessage), Math.min(timeoutMs, 25000) + 500);
  });
  const nav = await state.send('Page.navigate', { url: startUrl });
  if (nav?.errorText) throw new Error(`打开页面失败：${nav.errorText}`);
  await loaded;
  // 有些站点（谷歌 Lens 的 v3/upload）没有页面上的上传入口，得自己塞一个 form：
  // 用 prepareExpression 在页面里造出 <input type=file>，再走同一条「真选文件」的路。
  if (prepareExpression) {
    try { await state.send('Runtime.evaluate', { expression: prepareExpression, returnByValue: true, awaitPromise: true }); } catch {}
    await sleep(300);
  }
  const nodeIdByObject = async () => {
    try {
      const evaluated = await state.send('Runtime.evaluate', { expression: `document.querySelector(${JSON.stringify(fileSelector)})` });
      const objectId = evaluated?.result?.objectId;
      if (!objectId) return 0;
      const node = await state.send('DOM.requestNode', { objectId });
      return Number(node?.nodeId) || 0;
    } catch { return 0; }
  };

  // 等 input 出现（JS 渲染的站点要等）
  const deadline = Date.now() + Math.min(timeoutMs, 20000);
  let nodeId = 0;
  while (Date.now() < deadline) {
    if (prepareExpression) {
      nodeId = await nodeIdByObject();
      if (nodeId) break;
    }
    const doc = await state.send('DOM.getDocument', { depth: 2, pierce: false });
    const found = await state.send('DOM.querySelector', { nodeId: doc.root.nodeId, selector: fileSelector });
    if (found?.nodeId) { nodeId = found.nodeId; break; }
    await sleep(400);
  }
  if (!nodeId) throw new Error(`页面上找不到 ${fileSelector}（站点结构变了或需要交互）`);
  // 记下当前 URL：上传成功后通常会发生跳转，用「URL 变了」当第一条信号。
  const beforeUrl = String((await state.send('Runtime.evaluate', { expression: 'location.href', returnByValue: true }))?.result?.value ?? '');
  await state.send('DOM.setFileInputFiles', { files: [filePath], nodeId });
  if (submitExpression) {
    try { await state.send('Runtime.evaluate', { expression: submitExpression, returnByValue: true }); } catch {}
  }
  // 等结果：优先等 waitForExpression 变真；否则等一次 navigation/load 再 settle。
  if (waitForExpression) {
    const waitDeadline = Date.now() + Math.min(timeoutMs, 30000);
    while (Date.now() < waitDeadline) {
      try {
        const probe = await state.send('Runtime.evaluate', { expression: waitForExpression, returnByValue: true });
        if (probe?.result?.value) break;
      } catch { /* 跳转中的一瞬间页面上下文会消失，忽略继续等 */ }
      await sleep(500);
    }
    // 条件满足只代表「壳子在了」，结果卡片是异步渲染的，再给一段固定渲染时间
    await sleep(settleMs);
  } else {
    await new Promise((resolve) => {
      const timer = setTimeout(resolve, Math.min(timeoutMs, 25000));
      const onMessage = (event) => {
        let msg;
        try { msg = JSON.parse(String(event.data)); } catch { return; }
        if (msg?.method !== 'Page.loadEventFired') return;
        clearTimeout(timer);
        state.ws.removeEventListener('message', onMessage);
        setTimeout(resolve, settleMs);
      };
      state.ws.addEventListener('message', onMessage);
    });
    // 页面没跳转（纯 JS 上传）也要给渲染时间
    const afterUrl = String((await state.send('Runtime.evaluate', { expression: 'location.href', returnByValue: true }))?.result?.value ?? '');
    if (afterUrl === beforeUrl) await sleep(settleMs);
  }
  const result = await state.send('Runtime.evaluate', {
    expression: 'document.documentElement ? document.documentElement.outerHTML : ""',
    returnByValue: true
  });
  const html = String(result?.result?.value ?? '');
  const url = String((await state.send('Runtime.evaluate', { expression: 'location.href', returnByValue: true }))?.result?.value ?? '');
  if (extractExpression) {
    const extracted = await state.send('Runtime.evaluate', { expression: extractExpression, returnByValue: true, awaitPromise: true });
    return { html, url, data: extracted?.result?.value };
  }
  return { html, url };
}

export async function browserVisit({ url, waitForExpression = '', settleMs = 2200, extractExpression = '', timeoutMs = 30000, exe } = {}) {
  if (!hostAllowed(url)) throw new Error(`域名不在白名单：${hostOf(url)}`);
  const state = await ensureBrowser({ timeoutMs, exe });
  await state.send('Page.enable');
  const nav = await state.send('Page.navigate', { url });
  if (nav?.errorText) throw new Error(`打开页面失败：${nav.errorText}`);
  const condition = waitForExpression || 'document.readyState === "complete"';
  const deadline = Date.now() + Math.min(timeoutMs, 30000);
  while (Date.now() < deadline) {
    try {
      const probe = await state.send('Runtime.evaluate', { expression: condition, returnByValue: true });
      if (probe?.result?.value) break;
    } catch { /* 跳转中的一瞬间页面上下文会消失，忽略继续等 */ }
    await sleep(400);
  }
  await sleep(settleMs);
  const html = String((await state.send('Runtime.evaluate', {
    expression: 'document.documentElement ? document.documentElement.outerHTML : ""',
    returnByValue: true
  }))?.result?.value ?? '');
  const finalUrl = String((await state.send('Runtime.evaluate', { expression: 'location.href', returnByValue: true }))?.result?.value ?? '');
  if (!extractExpression) return { html, url: finalUrl };
  const extracted = await state.send('Runtime.evaluate', { expression: extractExpression, returnByValue: true, awaitPromise: true });
  return { html, url: finalUrl, data: extracted?.result?.value };
}

export const LENS_EXTRACT = `(() => {
  const isGoogle = (host) => /(^|\\.)google\\.[a-z.]+$/i.test(host);
  const isAsset = (host) => /(^|\\.)(gstatic|googleusercontent)\\.com$/i.test(host);
  const cleanTitle = (node) => {
    const heading = node.querySelector('h1,h2,h3,[role=heading]');
    const text = String(
      (heading && heading.textContent) ||
      node.getAttribute('aria-label') ||
      node.textContent || ''
    ).replace(/\\s+/g, ' ').trim();
    return text.slice(0, 200);
  };
  const rows = [];
  const cards = [];
  const seen = new Set();
  for (const a of document.querySelectorAll('a[href]')) {
    if (a.closest('header, footer, nav, [role=navigation]')) continue;
    const raw = a.getAttribute('href') || '';
    let u;
    try { u = new URL(raw, location.href); } catch (e) { continue; }
    if (u.protocol !== 'https:') continue;
    const title = cleanTitle(a);
    if (!title) continue;
    // 谷歌视觉搜索的结果卡片全是 /goto?url=<不透明 token>：真实域名只有浏览器自己知道，
    // 交给外面用 CDP 请求拦截去解（页面里 fetch 会吃 CORS）。
    if (isGoogle(u.hostname) && u.pathname === '/goto' && u.searchParams.get('url')) {
      if (cards.length < 24) cards.push({ wrapper: u.href, title });
      continue;
    }
    if (isGoogle(u.hostname) || isAsset(u.hostname)) {
      const wrapped = u.searchParams.get('url') || u.searchParams.get('q') || '';
      if (!/^https?:\\/\\//.test(wrapped) || seen.has(wrapped)) continue;
      seen.add(wrapped);
      rows.push({ url: wrapped, title });
      continue;
    }
    if (seen.has(u.href)) continue;
    seen.add(u.href);
    rows.push({ url: u.href, title });
  }
  const bodyText = document.body ? document.body.innerText.slice(0, 4000) : '';
  return JSON.stringify({
    url: location.href,
    count: rows.length,
    cards: cards,
    results: rows,
    captcha: /unusual traffic|our systems have detected/i.test(bodyText) || /\\/sorry\\//.test(location.href),
    empty: /No matches|No results|找不到相符|没有找到|未找到/i.test(bodyText)
  });
})()`;

async function resolveLensGoto(state, wrapperUrl, { timeoutMs = 12000 } = {}) {
  const isGoogleHost = (url) => {
    try { return /(^|\.)google\.[a-z.]+$/i.test(new URL(url).hostname); } catch { return true; }
  };
  try { await state.send('Fetch.enable', { patterns: [{ urlPattern: '*', requestStage: 'Request' }] }); } catch { return ''; }
  const hit = new Promise((resolve) => {
    const timer = setTimeout(() => resolve(''), timeoutMs);
    const onMessage = (event) => {
      let msg;
      try { msg = JSON.parse(String(event.data)); } catch { return; }
      if (msg?.method !== 'Fetch.requestPaused') return;
      const requestId = msg.params?.requestId;
      const url = String(msg.params?.request?.url ?? '');
      if (!requestId) return;
      if (isGoogleHost(url)) {
        state.send('Fetch.continueRequest', { requestId }).catch(() => {});
        return;
      }
      clearTimeout(timer);
      state.ws.removeEventListener('message', onMessage);
      state.send('Fetch.failRequest', { requestId, errorReason: 'Aborted' }).catch(() => {});
      resolve(url);
    };
    state.ws.addEventListener('message', onMessage);
    setTimeout(() => state.ws.removeEventListener('message', onMessage), timeoutMs + 500);
  });
  try { await state.send('Page.navigate', { url: wrapperUrl }); } catch {}
  const found = await hit;
  try { await state.send('Page.stopLoading'); } catch {}
  try { await state.send('Fetch.disable'); } catch {}
  return found;
}

const LENS_SOCIAL_RE = /^(x|twitter|推特|instagram|ig|ins|微博|weibo|bilibili|哔哩|tiktok|抖音|facebook|fb|threads|xiaohongshu|小红书)/i;

const LENS_SOCIAL_HOST_RE = /^https?:\/\/(?:www\.|m\.)?(?:x|twitter|instagram|weibo|bilibili|tiktok|facebook|threads|xiaohongshu)\.(?:com|net)\//i;

export async function googleLensSearch(bytes, mimeType, { hl = 'zh-CN', timeoutMs = 45000, exe, tempDir, debug = false, exactPass = true } = {}) {
  if (!bytes || !bytes.length) throw new Error('没有图片');
  const dir = tempDir || os.tmpdir();
  const ext = /png/i.test(String(mimeType ?? '')) ? 'png' : 'jpg';
  const file = path.join(dir, `fish-lens-${Date.now()}-${Math.random().toString(16).slice(2, 8)}.${ext}`);
  fs.writeFileSync(file, bytes);
  const prepare = [
    '(function () {',
    "  if (document.getElementById('fishLensForm')) return 'exists';",
    "  var form = document.createElement('form');",
    "  form.id = 'fishLensForm'; form.method = 'POST'; form.enctype = 'multipart/form-data';",
    "  form.action = 'https://lens.google.com/v3/upload?hl=" + hl + "';",
    "  form.target = '_self'; form.style.display = 'none';",
    "  var picker = document.createElement('input');",
    "  picker.type = 'file'; picker.name = 'encoded_image'; picker.id = 'fishLensFile';",
    '  form.appendChild(picker);',
    "  var marker = document.createElement('input');",
    "  marker.type = 'hidden'; marker.name = 'image_content'; marker.value = '';",
    '  form.appendChild(marker);',
    '  document.body.appendChild(form);',
    "  return 'ok';",
    '})()'
  ].join('\n');
  try {
    const out = await browserFileUploadHtml({
      startUrl: 'https://www.google.com/',
      filePath: file,
      fileSelector: '#fishLensFile',
      prepareExpression: prepare,
      submitExpression: "document.getElementById('fishLensForm').submit()",
      // 跳转到结果页之后还有一段 JS 渲染：只看 URL 会抓到一张空壳，必须等结果卡片真落地
      waitForExpression: 'document.body && document.body.innerText.length > 400 && document.querySelectorAll("a[href]").length > 25',
      extractExpression: LENS_EXTRACT,
      settleMs: 2500,
      timeoutMs: Math.max(timeoutMs, 30000),
      exe
    });
    let page = out?.data;
    if (typeof page === 'string') {
      try { page = JSON.parse(page); } catch { page = {}; }
    }
    page = page && typeof page === 'object' ? page : {};
    if (page.captcha) throw new Error('GOOGLE_CAPTCHA：谷歌要求验证，稍后再试');
    const state = await ensureBrowser({ timeoutMs: Math.max(timeoutMs, 30000), exe });
    // 一页结果分两段解析：先拿结果卡片，再逐条解出 /goto?url= 背后的真实域名。
    const collectFrom = async (parsed) => {
      const out2 = { rows: Array.isArray(parsed?.results) ? parsed.results.slice() : [], cards: Array.isArray(parsed?.cards) ? parsed.cards : [] };
      if (!out2.cards.length) return out2.rows;
      // 社交卡片优先解：它们最可能就是原帖/作者；解够 6 条就停，别把时间花在文章页上
      const social = out2.cards.filter((card) => LENS_SOCIAL_RE.test(String(card.title ?? '')));
      const queue = social.concat(out2.cards.filter((card) => !LENS_SOCIAL_RE.test(String(card.title ?? '')))).slice(0, 6);
      for (const card of queue) {
        const target = await resolveLensGoto(state, String(card.wrapper ?? ''), { timeoutMs: 12000 });
        if (!target) continue;
        if (out2.rows.some((row) => String(row?.url ?? '') === target)) continue;
        const cardTitle = String(card.title ?? '').slice(0, 200);
        out2.rows.push({ url: target, title: cardTitle, authorName: socialNameFromTitle(cardTitle) });
      }
      return out2.rows;
    };
    const visualRows = await collectFrom(page);
    const looksSocial = (list) => list.some((row) => LENS_SOCIAL_RE.test(String(row?.title ?? '')) || LENS_SOCIAL_HOST_RE.test(String(row?.url ?? '')));
    // 「完全匹配」= 同一张图在网上的原出处，通常直接就是原帖；外观相似则只是长得像。
    // 外观那页已经捞到社交账号就不再跑第二趟（省 5 秒），否则补一趟。
    let exactRows = [];
    if (exactPass !== false && !looksSocial(visualRows)) {
      const exactUrl = (() => {
        try {
          const u = new URL(String(out?.url ?? ''));
          if (!/^https:\/\/www\.google\.[a-z.]+\/search/i.test(u.href)) return '';
          u.searchParams.set('udm', '48');
          return u.href;
        } catch { return ''; }
      })();
      if (exactUrl) {
        try {
          const visit = await browserVisit({
            url: exactUrl,
            waitForExpression: 'document.body && document.querySelectorAll("a[href]").length > 20',
            extractExpression: LENS_EXTRACT,
            settleMs: 2200,
            timeoutMs: Math.max(timeoutMs, 30000),
            exe
          });
          let exactPage = visit?.data;
          if (typeof exactPage === 'string') {
            try { exactPage = JSON.parse(exactPage); } catch { exactPage = {}; }
          }
          if (exactPage && !exactPage.captcha) {
            exactRows = (await collectFrom(exactPage)).map((row) => ({ ...row, exact: true }));
          }
        } catch { /* 完全匹配这趟失败不影响主结果，视觉结果已经在手上 */ }
      }
    }
    const rows = exactRows.concat(visualRows);
    const mapped = rows
      .filter((row) => row && typeof row.url === 'string')
      .map((row) => ({ url: row.url, title: String(row.title ?? '').slice(0, 200), similarity: null, sourceUrl: row.url }));
    return debug ? { rows: mapped, page, exactCount: exactRows.length, finalUrl: out?.url ?? '' } : mapped;
  } catch (error) {
    const message = String(error?.message ?? '');
    if (/ERR_CONNECTION|ERR_NAME_NOT_RESOLVED|ERR_TUNNEL|ERR_PROXY|ERR_TIMED_OUT/i.test(message)) {
      throw new Error('GOOGLE_UNREACHABLE：谷歌连不上（猫猫云没开或系统代理没开）');
    }
    throw error;
  } finally {
    try { fs.rmSync(file, { force: true }); } catch {}
  }
}

async function saucenaoSearch(bytes, mimeType, { timeoutMs, onLog } = {}) {
  const form = new FormData();
  form.append('file', new Blob([bytes], { type: mimeType || 'image/png' }), 'image.' + (mimeType === 'image/jpeg' ? 'jpg' : 'png'));
  form.append('db', '999');
  form.append('output_type', '0');
  const url = 'https://saucenao.com/search.php';
  await validateFetchUrl(url);
  const response = await fetch(url, {
    method: 'POST',
    body: form,
    redirect: 'follow',
    headers: { 'User-Agent': BROWSER_UA, Accept: 'text/html,application/xhtml+xml' },
    signal: AbortSignal.timeout(timeoutMs)
  });
  if (response.status === 403) {
    const error = new Error('SauceNAO 限流（403），至少等 60 秒再试');
    error.code = 'RATE_LIMITED';
    throw error;
  }
  if (!response.ok) throw new Error(`SauceNAO HTTP ${response.status}`);
  const html = await response.text();
  return parseSaucenao(html);
}

export function parseSaucenao(html) {
  const text = String(html ?? '');
  const blocks = text.split(/<div class="result\b/).slice(1);
  if (!blocks.length) {
    // 有些版本用 <div id="res<index>" class="result">，退一步按 similarity 直接抓
    const fallback = [];
    const re = /resultsimilarityinfo[^>]*>\s*([\d.]+)%/g;
    let m;
    while ((m = re.exec(text))) fallback.push({ similarity: Number(m[1]) / 100 });
    return fallback;
  }
  const candidates = [];
  for (const block of blocks) {
    const simMatch = block.match(/resultsimilarityinfo[^>]*>\s*([\d.]+)%/)
      || block.match(/similarity-info[^>]*>[\s\S]{0,120}?([\d.]+)%/)
      || block.match(/([\d.]+)%/);
    const similarity = simMatch ? Number(simMatch[1]) / 100 : null;

    const titleMatch = block.match(/class="resulttitle"[\s\S]{0,400}?<strong[^>]*>([\s\S]*?)<\/strong>/i)
      || block.match(/class="resulttitle"[\s\S]{0,200}?>\s*([^<]{2,200})</i);
    const title = titleMatch ? stripTags(titleMatch[1]) : '';

    // 结果里所有外链：第一个一般就是图源
    const links = [];
    const hrefRe = /href="([^"]+)"/g;
    let hm;
    while ((hm = hrefRe.exec(block))) {
      const href = absUrl(hm[1], 'https://saucenao.com/');
      if (!href) continue;
      const host = hostOf(href);
      if (!host || host.endsWith('saucenao.com')) continue;
      if (!links.includes(href)) links.push(href);
    }

    // 作者行：SauceNAO 实际写的是 `Member: <a href=...>作者名</a>`（pixiv 老格式 member.php?id=），
    // 也有 `Author:` 的写法 —— 两种都认，抓错了顶多是空，不会误认。
    const authorMatch = block.match(/(?:Member|Author)[\s\S]{0,240}?<a\b[^>]*href="([^"]+)"[^>]*>([\s\S]*?)<\/a>/i)
      || block.match(/author[^>]*>[\s\S]{0,200}?href="([^"]+)"/i);
    const authorUrl = authorMatch ? absUrl(authorMatch[1], 'https://saucenao.com/') : '';
    // 作者名（如 `豊栄@ﾄﾞﾔｧ…`）：拿它去搜推特比拿作品标题搜准得多。
    const authorName = authorMatch && authorMatch[2] ? trimText(stripTags(authorMatch[2]), 40) : '';

    const snippet = trimText(stripTags(block), 200);
    if (!links.length && !title) continue;
    candidates.push({
      engine: 'saucenao',
      similarity,
      title,
      sourceUrl: links[0] ?? '',
      authorUrl,
      authorName,
      host: hostOf(links[0] ?? authorUrl),
      snippet,
      links
    });
  }
  return candidates;
}

export function parseIqdb(html) {
  const text = String(html ?? '');
  if (/Place in queue|under high load/i.test(text)) {
    const error = new Error('IQDB 在排队（站点高负载），过一会儿再试');
    error.code = 'QUEUED';
    throw error;
  }
  if (/No relevant matches/i.test(text)) return [];
  const links = [];
  const re = /<a\b[^>]*href="([^"]+)"[^>]*>([\s\S]*?)<\/a>/gi;
  let m;
  while ((m = re.exec(text))) {
    const url = absUrl(String(m[1]).replace(/^\/\//, 'https://'), 'https://iqdb.org/');
    if (!url) continue;
    const host = hostOf(url);
    if (!host || host.endsWith('iqdb.org')) continue;
    if (/\.(?:css|js|ico|png|jpe?g|gif|svg)(?:\?|$)/i.test(url)) continue;
    if (links.some((item) => item.url === url)) continue;
    links.push({ url, host, title: trimText(stripTags(m[2]), 100) });
  }
  const sim = text.match(/(\d{1,3})%\s*similarity/i);
  const similarity = sim ? Number(sim[1]) / 100 : null;
  return links.slice(0, 12).map((item) => ({
    engine: 'iqdb',
    similarity,
    title: item.title,
    sourceUrl: item.url,
    authorUrl: '',
    host: item.host,
    snippet: '',
    links: [item.url]
  }));
}

async function iqdbSearch(bytes, mimeType, { timeoutMs, onLog } = {}) {
  const form = new FormData();
  form.append('file', new Blob([bytes], { type: mimeType || 'image/png' }), 'image.' + (mimeType === 'image/jpeg' ? 'jpg' : 'png'));
  for (const n of [1, 2, 3, 4, 5, 6]) form.append('service[]', String(n));
  const url = 'https://iqdb.org/';
  await validateFetchUrl(url);
  const response = await fetch(url, {
    method: 'POST',
    body: form,
    redirect: 'follow',
    headers: { 'User-Agent': BROWSER_UA, Accept: 'text/html' },
    signal: AbortSignal.timeout(Math.max(timeoutMs, 35000))
  });
  if (!response.ok) throw new Error(`IQDB HTTP ${response.status}`);
  return parseIqdb(await response.text());
}

export function parseTracemoe(payload) {
  const list = Array.isArray(payload?.result) ? payload.result : [];
  const out = [];
  const seen = new Set();
  for (const item of list.slice(0, 10)) {
    // 0.87 以下基本是「随便一个番的某帧」，真命中一般 0.9 以上 —— 低于门槛的宁可不要，
    // 否则每次都会往结果里塞十条无关番剧。
    const similarity = Number.isFinite(item?.similarity) ? item.similarity : 0;
    if (similarity < 0.87) continue;
    const anilistId = item?.anilist?.id ?? item?.anilist?.anime_id ?? null;
    const title = item?.anilist?.title?.native || item?.anilist?.title?.romaji || item?.anilist?.title?.english || item?.filename || '';
    const sourceUrl = anilistId ? `https://anilist.co/anime/${anilistId}` : '';
    if (!sourceUrl || seen.has(sourceUrl)) continue;
    seen.add(sourceUrl);
    const episode = Number.isFinite(item?.episode) ? ` 第${item.episode}集` : '';
    out.push({
      engine: 'tracemoe',
      similarity,
      title: trimText(`${title}${episode}`, 120),
      sourceUrl,
      authorUrl: '',
      host: 'anilist.co',
      snippet: trimText(String(item?.filename ?? ''), 120),
      links: [sourceUrl]
    });
    if (out.length >= 3) break;
  }
  return out;
}

async function tracemoeSearch(bytes, mimeType, { timeoutMs } = {}) {
  const form = new FormData();
  form.append('image', new Blob([bytes], { type: mimeType || 'image/png' }), 'image.' + (mimeType === 'image/jpeg' ? 'jpg' : 'png'));
  const url = 'https://api.trace.moe/search?anilistInfo';
  await validateFetchUrl(url);
  const response = await fetch(url, {
    method: 'POST',
    body: form,
    headers: { 'User-Agent': BROWSER_UA, Accept: 'application/json' },
    signal: AbortSignal.timeout(timeoutMs)
  });
  if (!response.ok) throw new Error(`trace.moe HTTP ${response.status}`);
  return parseTracemoe(await response.json());
}













export function browserResultExpression(engine) {
  const extract = function (kind) {
    const text = (document.body?.innerText || '').slice(0, 16000);
    const captcha = /\/(?:sorry|showcaptcha)(?:[/?]|$)/i.test(location.pathname) ||
      /verify (?:that )?you(?: are|'re) (?:human|not a robot)|unusual traffic|are you a robot|подтвердите[\s\S]{0,80}не робот|人机验证|安全验证|请输入验证码|请完成以下验证/i.test(text);
    let rows = [], uploaded = false;
    if (kind === 'bing') {
      uploaded = new URL(location.href).searchParams.has('bcid');
      for (const element of Array.from(document.querySelectorAll('a[m]')).slice(0, 150)) {
        try {
          const value = JSON.parse(element.getAttribute('m'));
          if (typeof value.purl === 'string') rows.push({ url: value.purl, title: value.t || element.getAttribute('aria-label') || '' });
        } catch {}
      }
      for (const element of Array.from(document.querySelectorAll('.iacf_info a.iacf_dm[href]')).slice(0, 60)) {
        try {
          let url = new URL(element.href);
          if (url.hostname === 'bing.com' || url.hostname.endsWith('.bing.com')) {
            const encoded = url.searchParams.get('u');
            if (!encoded?.startsWith('a1')) continue;
            const base64 = encoded.slice(2).replace(/-/g, '+').replace(/_/g, '/');
            const decoded = atob(base64 + '='.repeat((4 - base64.length % 4) % 4));
            url = new URL(new TextDecoder().decode(Uint8Array.from(decoded, character => character.charCodeAt(0))));
          }
          if (!['http:', 'https:'].includes(url.protocol) || url.hostname === 'bing.com' || url.hostname.endsWith('.bing.com')) continue;
          rows.push({ url: url.href, title: element.closest('.iacfmit')?.querySelector('.iacf_tt a')?.textContent || element.textContent });
        } catch {}
      }
    } else if (kind === 'yandex') {
      uploaded = new URL(location.href).searchParams.has('cbir_id');
      rows = Array.from(document.querySelectorAll('.CbirSites-ItemTitle a[href]')).slice(0, 30)
        .map(element => ({ url: element.href, title: element.textContent }));
    } else if (kind === 'baidu') {
      uploaded = location.pathname === '/s';
      rows = Array.from(document.querySelectorAll('.graph-same-list-item a[href], .general-imgcol-item[href]')).slice(0, 30)
        .map(element => ({ url: element.href, title: element.textContent }));
    }
    return { captcha, ready: document.readyState === 'complete' && (uploaded || rows.length > 0),
      rows: rows.slice(0, 30).map(row => ({ url: String(row.url).slice(0, 2048), title: String(row.title || '').trim().slice(0, 200) })) };
  };
  return `(${extract.toString()})(${JSON.stringify(engine)})`;
}

export async function browserImageSearch(engine, bytes, mimeType, { timeoutMs = 45000 } = {}) {
  const pages = {
    baidu: { startUrl: 'https://graph.baidu.com/pcpage/index?tpl_from=pc', fileSelector: 'input.general-upload-file',
      prepareExpression: 'document.querySelector(".graph-d20-search-wrapper-camera")?.click()' },
    bing: { startUrl: 'https://www.bing.com/images', fileSelector: '#sb_fileinput',
      prepareExpression: 'document.querySelector("#sb_sbi")?.click()' },
    yandex: { startUrl: 'https://yandex.com/images/', fileSelector: 'input.CbirCore-FileInput',
      prepareExpression: 'document.querySelector(".HeaderDesktopActions-CbirButton")?.click()' },
  };
  if (!pages[engine]) throw new Error('invalid_input');
  const file = path.join(os.tmpdir(), `al1s-${engine}-${Date.now()}.${mimeType === 'image/jpeg' ? 'jpg' : 'png'}`);
  fs.writeFileSync(file, bytes);
  const expression = browserResultExpression(engine);
  try {
    const result = await browserFileUploadHtml({ ...pages[engine], filePath: file, timeoutMs,
      settleMs: 800, waitForExpression: `(() => { const page = ${expression}; return page.captcha || page.ready; })()`,
      extractExpression: expression });
    const page = result?.data;
    if (page?.captcha) { const error = new Error('需要服务商验证'); error.code = 'SERVICE_VERIFICATION'; throw error; }
    return (page?.rows || []).map(row => ({ engine, title: row.title, url: row.url, sourceUrl: row.url,
      similarity: null, host: hostOf(row.url), links: [row.url] }));
  } finally {
    fs.rmSync(file, { force: true });
  }
}

export async function reverseSearch(bytes, mimeType, { engines, timeoutMs = 25000, onLog, browserExe, tempDir, proxy = '' } = {}) {
  // 浏览器是单例、代理是启动参数：本次要走的通道先摆好（空串 = 直连）
  setBrowserProxy(proxy);
  const list = (Array.isArray(engines) && engines.length ? engines : ['saucenao'])
    .filter((id) => ENGINE_IDS.includes(id));
  const candidates = [];
  const failures = [];
  const enginesUsed = [];

  let lensResult;
  const runEngine = async (engine) => {
    if (engine === 'saucenao') return saucenaoSearch(bytes, mimeType, { timeoutMs, onLog });
    if (engine === 'iqdb') return iqdbSearch(bytes, mimeType, { timeoutMs, onLog });
    if (engine === 'tracemoe') return tracemoeSearch(bytes, mimeType, { timeoutMs, onLog });
    if (engine === 'lens' || engine === 'google') {
      lensResult ??= googleLensSearch(bytes, mimeType, { timeoutMs: Math.max(timeoutMs, 30000), exe: browserExe, tempDir });
      return lensResult;
    }
    if (['baidu', 'bing', 'yandex'].includes(engine)) {
      return browserImageSearch(engine, bytes, mimeType, { timeoutMs });
    }
    throw new Error('未实现的引擎');
  };

  const record = async (engine, task) => {
    const started = Date.now();
    try {
      const found = await task();
      enginesUsed.push(engine);
      if (Array.isArray(found) && found.length) {
        for (const item of found) candidates.push({ ...item, engine });
      } else {
        failures.push({ engine, reason: '空结果' });
      }
      if (onLog) onLog(`[鱼鱼找鸡] ${engine} 完成 ${Date.now() - started}ms，结果 ${Array.isArray(found) ? found.length : 0} 条`);
    } catch (error) {
      const reason = String(error?.message ?? error);
      failures.push({ engine, reason });
      if (onLog) onLog(`[鱼鱼找鸡] ${engine} 失败 ${Date.now() - started}ms：${reason}`);
    }
  };

  // 纯网络的三个引擎并发跑（互不影响），浏览器那台独占一个 page，必须串行。
  const NETWORK = new Set(['saucenao', 'iqdb', 'tracemoe']);
  const parallel = list.filter((engine) => NETWORK.has(engine));
  const serial = list.filter((engine) => !NETWORK.has(engine));
  await Promise.all(parallel.map((engine) => record(engine, () => runEngine(engine))));
  for (const engine of serial) {
    await record(engine, () => runEngine(engine));
    if (failures.some((item) => item.engine === engine && /RATE_LIMITED|403/i.test(item.reason))) await sleep(1200);
  }
  return { candidates, failures, enginesUsed };
}

const PLATFORM_RULES = [
  {
    platform: 'twitter',
    re: /^https?:\/\/(?:www\.|mobile\.|m\.)?(?:twitter|x)\.com\/([A-Za-z0-9_]{2,20})(?:\/|$|\?)/i,
    // 命中的常常是某条推文（/status/…），但人问的是「账号」，所以一律收敛到主页地址。
    clean: (m) => ({
      handle: '@' + m[1],
      handleKey: m[1].toLowerCase(),
      url: `https://x.com/${m[1]}`
    })
  },
  {
    platform: 'weibo',
    re: /^https?:\/\/(?:www\.|m\.)?weibo\.(?:com|cn)\/(?:u\/|n\/)?(\d{6,}|[A-Za-z0-9_\-]{3,40})(?:\/|$|\?)/i,
    clean: (m) => ({ handle: m[1], handleKey: m[1].toLowerCase() })
  },
  {
    platform: 'bilibili',
    re: /^https?:\/\/(?:space\.bilibili\.com|www\.bilibili\.com\/space)\/(\d{3,})(?:\/|$|\?)/i,
    clean: (m) => ({ handle: m[1], handleKey: m[1] })
  },
  {
    platform: 'instagram',
    re: /^https?:\/\/(?:www\.)?instagram\.com\/([A-Za-z0-9_.]{2,30})\/?(?:\?|$)/i,
    clean: (m) => ({ handle: '@' + m[1], handleKey: m[1].toLowerCase() })
  },
  {
    platform: 'pixiv',
    // 两种真实形态：新站 /users/<id>，老站 /member.php?id=<id>（SauceNAO 的 Member 行就是后者）
    re: /^https?:\/\/(?:www\.)?pixiv\.net\/(?:(?:en\/)?users\/(\d{2,})|member\.php\?(?:[^#]*&)?id=(\d{2,}))/i,
    clean: (m) => {
      const id = m[1] ?? m[2];
      return { handle: id, handleKey: id, url: `https://www.pixiv.net/users/${id}` };
    }
  }
];

const BILIBILI_AUTHOR_RE = /\/(?:opus|video|read)\/.*?(?:mid=|space\.bilibili\.com\/)(\d{3,})/i;

const PLATFORM_WEIGHT = { twitter: 1, weibo: 2, bilibili: 3, instagram: 4, pixiv: 9 };

const ARTWORK_PLATFORMS = new Set(['pixiv']);

const PATH_DENY = {
  weibo: ['ttarticle', 'p', 'show', 'status', 'detail', 'photo', 'video', 'article', 'fav', 'like', 'comment', 'search', 'hot', 'topic', 'tv', 'page', 's', 'weibo', 'login', 'signup', 'reg'],
  twitter: ['i', 'intent', 'share', 'home', 'search', 'hashtag', 'status', 'explore', 'notifications', 'messages', 'settings', 'login', 'signup', 'tos', 'privacy', 'account'],
  instagram: ['p', 'reel', 'reels', 'explore', 'accounts', 'stories', 'tv', 'about', 'legal', 'directory'],
  bilibili: ['video', 'read', 'opus', 'bangumi', 'search', 'account'],
  pixiv: ['artworks', 'i', 'en', 'tags', 'search', 'ranking', 'novel', 'ajax']
};

function matchPlatform(url) {
  for (const rule of PLATFORM_RULES) {
    const m = String(url ?? '').match(rule.re);
    if (!m) continue;
    const handle = String(m[1] ?? '');
    const deny = PATH_DENY[rule.platform] ?? [];
    if (deny.includes(handle.toLowerCase())) continue;
    if (rule.platform === 'weibo') {
      // weibo.com/123456 这种纯数字才是 uid；weibo.com/abc 是昵称路径，也能用
      if (!/^\d+$/.test(handle) && !/^[A-Za-z0-9_\-]{3,}$/.test(handle)) continue;
    }
    if (rule.platform === 'instagram' && /^(p|reel|explore|accounts|stories)$/i.test(handle)) continue;
    if (rule.platform === 'twitter' && /^(i|intent|share|home|search)$/i.test(handle)) continue;
    const cleaned = rule.clean(m);
    // clean() 可以给出归一化后的 url（比如 pixiv 老站 member.php → /users/<id>）
    return { platform: rule.platform, ...cleaned, url: cleaned.url || String(url) };
  }
  return null;
}

export function looksLikePersonName(value) {
  const text = String(value ?? '').trim();
  if (text.length < 2 || text.length > 24) return false;
  if (/["':：/|]/.test(text)) return false;
  if (/\b(on|via|by)\s+(x|twitter|instagram|ig|weibo|bilibili|tiktok|facebook|threads)\b/i.test(text)) return false;
  return true;
}

export function normalizePersonName(value) {
  return String(value ?? '')
    .toLowerCase()
    .replace(/[\s\-_·・.,，。:：;；!！?？'"“”‘’()（）\[\]【】{}<>《》|/\\~—–]+/g, '');
}

export function dominantPersonName(candidates, { minHits = 1, minPrefix = 4 } = {}) {
  const list = Array.isArray(candidates) ? candidates : [];
  const titles = list
    .map((candidate) => normalizePersonName(`${candidate?.title ?? ''} ${candidate?.snippet ?? ''}`))
    .filter((text) => text.length >= minPrefix);
  if (!titles.length) return { name: '', prefix: '', hits: 0 };
  const names = new Map();
  const add = (raw) => {
    const key = normalizePersonName(raw);
    if (key.length < minPrefix || names.has(key)) return;
    names.set(key, String(raw ?? '').trim());
  };
  for (const candidate of list) {
    add(candidate?.authorName);
    add(profileTitleName(String(candidate?.title ?? '')).name);
    add(socialNameFromTitle(String(candidate?.title ?? '')));
    // 标题里写的名字（`CN : 阿薰kaOri`）也是证据：同一批结果里它出现在好几条标题上，
    // 就说明这张图讲的是这个人 —— 哪怕账号卡片是别人发的。
    add(nameFromTitleMention(String(candidate?.title ?? '')));
  }
  let best = { name: '', prefix: '', hits: 0 };
  // 短名先占位：同票时留「阿薰kaori」这种干净写法，而不是「阿薰kaOriCOSPlayerVN」。
  const keys = [...names.keys()].sort((a, b) => a.length - b.length);
  for (const key of keys) {
    // 从长到短试前缀：「阿薰kaori防盗版」整串只命中 1 条，砍到「阿薰kaori」就命中好几条
    for (let len = Math.min(key.length, 12); len >= minPrefix; len -= 1) {
      const head = key.slice(0, len);
      const hits = titles.filter((text) => text.includes(head)).length - 1;
      if (hits < minHits) continue;
      if (hits > best.hits) best = { name: names.get(key) ?? key, prefix: head, hits };
      break;
    }
  }
  return best;
}

export function extractAccounts(candidates, { max = 3, onDrop = null, strictNames = true } = {}) {
  const out = [];
  const seen = new Set();
  const list = Array.isArray(candidates) ? candidates : [];
  for (const candidate of list) {
    const authorHit = candidate?.authorUrl ? matchPlatform(candidate.authorUrl) : null;
    const authorKey = authorHit ? authorHit.platform + '|' + authorHit.handleKey : '';
    const urls = [];
    for (const value of [candidate?.authorUrl, candidate?.sourceUrl, candidate?.url, ...(candidate?.links ?? [])]) {
      if (value) urls.push(value);
    }
    // 标题/摘要里偶尔也带完整链接
    for (const text of [candidate?.title, candidate?.snippet]) {
      const found = String(text ?? '').match(/https?:\/\/[^\s"'<>）)]+/g);
      if (found) urls.push(...found);
    }
    for (const url of urls) {
      const hit = matchPlatform(url);
      if (!hit) continue;
      const dedupe = hit.platform + '|' + hit.handleKey;
      const profileName = profileTitleName(candidate?.title);
      const fallbackName = authorNameFromTitle(candidate?.title);
      const ownName =
        profileName.name ||
        socialNameFromTitle(candidate?.title) ||
        String(candidate?.authorName ?? '') ||
        (dedupe === authorKey || !looksLikePersonName(fallbackName) ? '' : fallbackName);
      if (seen.has(dedupe)) {
        // 同一个号被多个引擎撞见时，谁先到并不代表谁的标题更完整（扫描日期在前、作者在后很常见），
        // 所以后面再遇到带名字的就补上。
        const existing = out.find((item) => item.platform + '|' + String(item.handle ?? '').replace(/^@/, '').toLowerCase() === dedupe);
        if (existing && !existing.authorName && ownName) existing.authorName = ownName;
        continue;
      }
      seen.add(dedupe);
      out.push({
        platform: hit.platform,
        handle: hit.handle,
        url: hit.url,
        // 作者行带出来的名字（`Member: ... <a>名字</a>`）比作品标题更像「这个人叫什么」
        authorName: ownName,
        confidence: candidate.weak ? 'weak' : 'direct',
        evidence: {
          engine: candidate.engine ?? '',
          similarity: candidate.similarity ?? null,
          sourceUrl: candidate.sourceUrl ?? ''
        }
      });
    }
    // bilibili 图文页：从 sourceUrl 里挖 mid
    const bili = String(candidate?.sourceUrl ?? '').match(BILIBILI_AUTHOR_RE);
    if (bili) {
      const dedupe = 'bilibili|' + bili[1];
      if (!seen.has(dedupe)) {
        seen.add(dedupe);
        out.push({
          platform: 'bilibili',
          handle: bili[1],
          url: `https://space.bilibili.com/${bili[1]}`,
          confidence: candidate.weak ? 'weak' : 'direct',
          evidence: {
            engine: candidate.engine ?? '',
            similarity: candidate.similarity ?? null,
            sourceUrl: candidate.sourceUrl ?? ''
          }
        });
      }
    }
  }
  // 同一张图/同一条原帖只能对应一个作者：SauceNAO 常同时给出
  // `weibo.com/n/昵称` 与 `weibo.com/u/数字uid` —— 那是一个人，不能当成两个账号报出去。
  // 归一规则：按 platform + 原帖地址分组，组内只留「最正式」的那条 URL。
  const canonicalScore = (account) => {
    const url = String(account.url ?? '');
    if (/\/u\/\d{3,}/.test(url)) return 3;              // weibo.com/u/<uid>
    if (/space\.bilibili\.com\/\d+/.test(url)) return 3;
    if (/members?\.php\?|pixiv\.net\/users\/\d+/.test(url)) return 3;
    if (/\/(?:n|profile)\//.test(url)) return 1;        // weibo.com/n/<昵称>：会 302 到 uid
    return 2;
  };
  const bySource = new Map();
  const rank = (account) => (account.confidence === 'direct' ? 0 : account.confidence === 'weak' ? 1 : 2);
  for (const account of out) {
    // 没有原帖地址时退回自己的 url 分组：否则「同平台但没 sourceUrl」的两个人会被当成同一个人，
    // 只留下一个（真机上 Lens 的候选是带 sourceUrl 的，但其他引擎不一定）。
    const group = `${account.platform}|${account.evidence?.sourceUrl || account.url || ''}`;
    const prev = bySource.get(group);
    if (!prev) { bySource.set(group, account); continue; }
    if (rank(account) < rank(prev)) { bySource.set(group, account); continue; }
    if (rank(account) === rank(prev) && canonicalScore(account) > canonicalScore(prev)) bySource.set(group, account);
  }
  const deduped = [...new Set(bySource.values())];
  // 同一个 cos 角色常有好几个 coser 各拍一版，Lens 会把别人的原帖一起带回来（查「尤诺」时
  // 混进另一个 coser 的推文就是这种情况）。判断「谁是这张图的人」看出现次数：某个名字（或它
  // 的前几个字）在多条结果的标题里都出现，说明整批结果都在讲同一个人；只出现一次的就是搭便车。
  // 名字对不上的号一律不报 —— 宁可少报，也别把小鲸鱼报成别人的号。
  const consensus = dominantPersonName(list);
  const artworkOnly = deduped.length > 0 && deduped.every((account) => ARTWORK_PLATFORMS.has(account.platform));
  const nameOf = (account) => normalizePersonName(account?.authorName);
  const namedMatch = consensus.prefix && !artworkOnly
    ? deduped.filter((account) => {
      const name = nameOf(account);
      if (!name) return false;
      return name.startsWith(consensus.prefix) || consensus.prefix.startsWith(name);
    })
    : [];
  // 只要认出了主轴，就只报「名字对得上」的号：对不上的、没名字的一律不报 ——
  // 报出去就是把别人的账号当成这个人（查尤诺那次报成 @Akane_ACZ 就是这么漏的）。
  // 主轴要求「同一串名字出现在 ≥2 条结果标题里」，所以单个候选的噪声名字不会触发这条。
  // strictNames=false 是给本人留的后门：有的作者压根不在标题里写名字，
  // 严格模式会变成「明明翻到了却报没查到」。关掉它就把所有号都报出来，
  // 由本人自己认。默认仍然是严格的那一套。
  const strictName = strictNames !== false && Boolean(consensus.prefix) && !artworkOnly;
  const keptList = strictName ? namedMatch : deduped;
  // 被「名字对不上主轴」挡掉的号要报给调用方：否则用户只看到「没查到」，
  // 不知道其实翻到了别人的帖子，只是没把它当成这个人。
  if (strictName && typeof onDrop === 'function') {
    for (const account of deduped) {
      if (namedMatch.includes(account)) continue;
      try {
        onDrop({ account, consensus });
      } catch {
        // 统计用的回调，出错也不能影响结果
      }
    }
  }

  // 排序：direct → weak（相似图）→ inferred；同级再按相似度降序、平台顺序
  keptList.sort((a, b) => {
    const ra = rank(a);
    const rb = rank(b);
    if (ra !== rb) return ra - rb;
    const sa = a.evidence?.similarity ?? -1;
    const sb = b.evidence?.similarity ?? -1;
    if (sb !== sa) return sb - sa;
    return (PLATFORM_WEIGHT[a.platform] ?? 9) - (PLATFORM_WEIGHT[b.platform] ?? 9);
  });
  return keptList.slice(0, Math.max(1, Number(max) || 3));
}

function platformLabel(platform) {
  const name = ({ twitter: 'Twitter', weibo: '微博', bilibili: 'B站', instagram: 'Instagram', pixiv: 'Pixiv' })[platform] ?? platform;
  return ARTWORK_PLATFORMS.has(platform) ? `${name}（画作平台）` : name;
}

export function authorNameFromTitle(title) {
  const text = trimText(stripTags(String(title ?? '')), 120);
  if (!text) return '';
  const cleaned = text
    .replace(/【[^】]*】|\[[^\]]*\]|（[^）]*）|\([^)]*\)/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
  const candidate = cleaned || text;
  return candidate.length >= 2 && candidate.length <= 24 ? candidate : '';
}

export function nameFromTitleMention(title) {
  const text = String(title ?? '');
  if (!text) return '';
  const patterns = [
    // 注意不要写 \bCN：`FacebookCN : 阿薰kaOri` 里 k 和 C 之间没有词边界，带上 \b 就匹配不到了
    /CN\s*[:：]\s*([\p{L}\p{N}_@.]{2,24})/iu,
    /(?:coser|cosplayer|cos)\s*[:：\-_]\s*([\p{L}\p{N}_@.]{2,24})/iu,
    /(?:博主|coser|cosplayer)(?![吧网站群])([\u4e00-\u9fff][\p{L}\p{N}_@.]{1,23})/iu
  ];
  for (const pattern of patterns) {
    const hit = text.match(pattern);
    if (!hit) continue;
    // 中文里常见「Coser吧…」「博主网…」，把开头的语气词/站点词削掉再当名字
    const name = String(hit[1] ?? '').replace(/^(?:吧|网|站|群|们|的)+/, '').trim();
    if (name && looksLikePersonName(name)) return name;
  }
  return '';
}

export function socialNameFromTitle(title) {
  const text = String(title ?? '').replace(/\s+/g, ' ').trim();
  if (!text) return '';
  const m = text.match(
    /^(?:X|Twitter|推特|Instagram|IG|Ins|TikTok|抖音|微博|Weibo|Bilibili|哔哩哔哩|Facebook|Threads)\s*(.{1,32}?)\s*on\s*(?:X|Twitter|Instagram|TikTok|Facebook|Threads|微博|Bilibili)\b/i
  );
  if (!m) return '';
  return m[1].trim().replace(/[:："'“”]+$/, '').slice(0, 40);
}

export function profileTitleName(title) {
  const text = String(title ?? '').replace(/\s+/g, ' ').trim();
  if (!text) return { name: '', handle: '' };
  const m = text.match(
    /^(?:X|Twitter|推特|Instagram|IG|Ins|TikTok|抖音|微博|Weibo|Bilibili|哔哩哔哩|Facebook|Threads)\s*(.{1,40}?)\s*[（(]\s*@?([A-Za-z0-9_.\-]{2,30})\s*[)）]/i
  );
  if (!m) return { name: '', handle: '' };
  const name = m[1].trim().replace(/[:：]+$/, '');
  return { name, handle: m[2] };
}

export function accountNameOf(account, candidates = []) {
  const url = String(account?.url ?? '');
  const nick = url.match(/weibo\.com\/n\/([^/?#]+)/i);
  if (nick) {
    try { return decodeURIComponent(nick[1]); } catch { return nick[1]; }
  }
  const handle = String(account?.handle ?? '').replace(/^@/, '');
  const own = String(account?.authorName ?? '').trim();
  if (own) return own;
  const source = account?.evidence?.sourceUrl ?? '';
  const list = Array.isArray(candidates) ? candidates : [];
  const same = list.find((c) => c?.sourceUrl && source && c.sourceUrl === source)
    ?? list.find((c) => c?.sourceUrl && c.title);
  const fromTitle = same
    ? profileTitleName(same.title).name || authorNameFromTitle(same.title)
    : '';
  if (fromTitle) return fromTitle;
  if (handle && !/^\d+$/.test(handle)) return handle;
  // 纯数字 id（pixiv 会员号 / 微博 uid）看不出是谁，别硬编名字
  return '未知';
}

function displayHandle(account) {
  const handle = String(account?.handle ?? '').replace(/^@/, '').trim();
  if (!handle) return '未知';
  return /^\d+$/.test(handle) ? handle : `@${handle}`;
}

export function formatReply({ accounts = [], candidates = [], enginesUsed = [], failures = [], cached = false, withImage = false, artworkDropped = 0, nameDropped = 0, consensusName = '', droppedHandles = [] } = {}) {
  const list = Array.isArray(accounts) ? accounts : [];
  // 认出主轴时，优先给「写着这个人名字」的原帖：那才是你要顺着找的那条。
  const pool = (Array.isArray(candidates) ? candidates : []).filter((c) => c?.sourceUrl);
  const consensusKey = normalizePersonName(consensusName);
  const decode = (value) => {
    try {
      return decodeURIComponent(String(value ?? ''));
    } catch {
      return String(value ?? '');
    }
  };
  const top = (consensusKey
    ? pool.find((candidate) => normalizePersonName(
      `${candidate?.title ?? ''} ${decode(candidate?.sourceUrl)}`
    ).includes(consensusKey))
    : null) ?? pool[0] ?? null;
  if (list.length) {
    const blocks = list.map((account) => {
      const url = String(account?.url ?? '').trim();
      const guess = account.confidence === 'inferred'
        ? '（推断，未核实）'
        : account.confidence === 'weak' ? '（相似图，未核实）' : '';
      const handle = `${displayHandle(account)}${url ? ` · ${url}` : ''}`;
      return [
        `🌐 平台：${platformLabel(account.platform)}`,
        `👤 名字：${accountNameOf(account, candidates)}`,
        `🆔 账号：${handle}${guess}`
      ].join('\n');
    });
    const head = `🎯 **鱼鱼找鸡结果**${cached ? '（缓存）' : ''}`;
    let text = [head, '', blocks.join('\n\n')].join('\n');
    // 只有画作平台的结果时，得说清楚这不是 coser 本人的号
    if (list.every((account) => ARTWORK_PLATFORMS.has(account?.platform))) {
      text += '\n\n· Pixiv 是画作平台（画师的作品页），不是 coser 本人的账号；真人号一般在推特';
    }
    if (text.length > 900) text = text.slice(0, 897) + '…';
    return text;
  }
  const tried = enginesUsed.length ? engineLabels(enginesUsed).join(' / ') : '';
  const why = failures.length ? `（${failures.map((f) => `${f.engine}:${trimText(f.reason, 30)}`).join('；')}）` : '';
  // 三种「没查到」要分开说，否则用户分不清是引擎没工作、还是翻到了但对不上人：
  //   · 一个引擎都没跑通 —— 是环境/网络问题（该看 why）
  //   · 跑通了、也翻到相似图 —— 是「对不上人」，比「都空」更接近事实
  //   · 跑通了但一片空白 —— 才是「私图/新图/裁过」
  const cacheTag = cached ? '（缓存）' : '';
  const head = !enginesUsed.length
    ? `❌ 这次没查成，一个引擎都没跑通${why ? ' ' + why : ''}`
    : String(candidates?.length ?? 0) > 0
      ? `❌ 没查到账号。${tried}${cacheTag}翻到 ${candidates.length} 条相似图，但没有能确认的账号${why ? ' ' + why : ''}`
      : `❌ 没查到账号。${tried}${cacheTag}，都空——这种一般是私图、新图，或者裁过${why ? ' ' + why : ''}`;
  const lines = [`🎯 **鱼鱼找鸡结果**`, '', head];
  if (Number(artworkDropped) > 0) {
    lines.push(`只翻到 ${Number(artworkDropped)} 张相似画作（相似度不够，没当成图源）；真人 coser 的号一般在推特`);
  }
  if (Number(nameDropped) > 0) {
    // 把被挡掉的 handle 也念出来：用户一眼能认出「这是另一个 coser 的号」。
    const handles = (Array.isArray(droppedHandles) ? droppedHandles : [])
      .map((handle) => String(handle ?? '').trim())
      .filter(Boolean)
      .slice(0, 3);
    const shown = handles.length ? `（${handles.join('、')}）` : '';
    lines.push(`翻到 ${Number(nameDropped)} 个别人的号${shown}，名字对不上${consensusName ? `「${trimText(consensusName, 24)}」` : '主轴'}，没当成这个人报`);
  }
  if (top) lines.push(`最接近的图源：${trimText(top.sourceUrl, 120)}`);
  let text = lines.join('\n');
  if (text.length > 900) text = text.slice(0, 897) + '…';
  return text;
}

export const ENGINE_LABELS = {
  saucenao: 'SauceNAO',
  lens: '谷歌 Lens',
  tracemoe: '动漫截图溯源',
  iqdb: 'IQDB',
  baidu: '百度识图',
  bing: '必应',
  yandex: 'Yandex',
  google: '谷歌识图'
};

export function engineLabels(engines) {
  const list = Array.isArray(engines) ? engines : [];
  return list.map((id) => ENGINE_LABELS[id] ?? String(id)).filter(Boolean);
}
