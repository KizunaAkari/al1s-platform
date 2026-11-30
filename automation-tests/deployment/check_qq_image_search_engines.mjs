import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import vm from 'node:vm';
import {execFileSync} from 'node:child_process';
import {fileURLToPath,pathToFileURL} from 'node:url';
import * as engine from '../../backend/al1s-backend/al1s/bot_image_search/vendor/engine.mjs';

// Golden text evaluated from the supplied v1.0.0 formatReply, without network or a model.
const cases = [
  {
    "name": "账号版式和多账号空行",
    "input": {
      "accounts": [
        {
          "platform": "twitter",
          "handle": "@example",
          "authorName": "白糖",
          "url": "https://x.com/example"
        },
        {
          "platform": "weibo",
          "handle": "12345678",
          "authorName": "白糖",
          "url": "https://weibo.com/u/12345678"
        }
      ]
    },
    "expected": "🎯 **鱼鱼找鸡结果**\n\n🌐 平台：Twitter\n👤 名字：白糖\n🆔 账号：@example · https://x.com/example\n\n🌐 平台：微博\n👤 名字：白糖\n🆔 账号：12345678 · https://weibo.com/u/12345678"
  },
  {
    "name": "Pixiv画师说明",
    "input": {
      "accounts": [
        {
          "platform": "pixiv",
          "handle": "12345",
          "authorName": "画师",
          "url": "https://www.pixiv.net/users/12345"
        }
      ]
    },
    "expected": "🎯 **鱼鱼找鸡结果**\n\n🌐 平台：Pixiv（画作平台）\n👤 名字：画师\n🆔 账号：12345 · https://www.pixiv.net/users/12345\n\n· Pixiv 是画作平台（画师的作品页），不是 coser 本人的账号；真人号一般在推特"
  },
  {
    "name": "全部引擎失败",
    "input": {
      "enginesUsed": [],
      "failures": [
        {
          "engine": "lens",
          "reason": "请求超时"
        }
      ]
    },
    "expected": "🎯 **鱼鱼找鸡结果**\n\n❌ 这次没查成，一个引擎都没跑通 （lens:请求超时）"
  },
  {
    "name": "相似图没有账号",
    "input": {
      "candidates": [
        {
          "sourceUrl": "https://example.test/photo",
          "title": "作品"
        }
      ],
      "enginesUsed": [
        "saucenao"
      ]
    },
    "expected": "🎯 **鱼鱼找鸡结果**\n\n❌ 没查到账号。SauceNAO翻到 1 条相似图，但没有能确认的账号\n最接近的图源：https://example.test/photo"
  },
  {
    "name": "正常请求为空",
    "input": {
      "enginesUsed": [
        "saucenao"
      ],
      "candidates": []
    },
    "expected": "🎯 **鱼鱼找鸡结果**\n\n❌ 没查到账号。SauceNAO，都空——这种一般是私图、新图，或者裁过"
  },
  {
    "name": "弱证据与推断标记",
    "input": {
      "accounts": [
        {
          "platform": "twitter",
          "handle": "test",
          "authorName": "示例",
          "url": "https://x.com/test",
          "confidence": "weak"
        },
        {
          "platform": "instagram",
          "handle": "test_2",
          "authorName": "示例",
          "url": "https://instagram.com/test_2/",
          "confidence": "inferred"
        }
      ]
    },
    "expected": "🎯 **鱼鱼找鸡结果**\n\n🌐 平台：Twitter\n👤 名字：示例\n🆔 账号：@test · https://x.com/test（相似图，未核实）\n\n🌐 平台：Instagram\n👤 名字：示例\n🆔 账号：@test_2 · https://instagram.com/test_2/（推断，未核实）"
  },
  {
    "name": "长回复沿原900字上限",
    "input": {
      "accounts": [
        {
          "platform": "twitter",
          "handle": "user_0",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_0"
        },
        {
          "platform": "twitter",
          "handle": "user_1",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_1"
        },
        {
          "platform": "twitter",
          "handle": "user_2",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_2"
        },
        {
          "platform": "twitter",
          "handle": "user_3",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_3"
        },
        {
          "platform": "twitter",
          "handle": "user_4",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_4"
        },
        {
          "platform": "twitter",
          "handle": "user_5",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_5"
        },
        {
          "platform": "twitter",
          "handle": "user_6",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_6"
        },
        {
          "platform": "twitter",
          "handle": "user_7",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_7"
        },
        {
          "platform": "twitter",
          "handle": "user_8",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_8"
        },
        {
          "platform": "twitter",
          "handle": "user_9",
          "authorName": "长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字",
          "url": "https://x.com/user_9"
        }
      ]
    },
    "expected": "🎯 **鱼鱼找鸡结果**\n\n🌐 平台：Twitter\n👤 名字：长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字\n🆔 账号：@user_0 · https://x.com/user_0\n\n🌐 平台：Twitter\n👤 名字：长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字\n🆔 账号：@user_1 · https://x.com/user_1\n\n🌐 平台：Twitter\n👤 名字：长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字\n🆔 账号：@user_2 · https://x.com/user_2\n\n🌐 平台：Twitter\n👤 名字：长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字\n🆔 账号：@user_3 · https://x.com/user_3\n\n🌐 平台：Twitter\n👤 名字：长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字\n🆔 账号：@user_4 · https://x.com/user_4\n\n🌐 平台：Twitter\n👤 名字：长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字长名字\n🆔 账号：@user_5 · https://x.com/user_5\n\n🌐 平台：Twitter\n👤 名字：长名字长…"
  }
];
for (const item of cases) test(item.name, () => assert.equal(engine.formatReply(item.input), item.expected));

test('native web engines receive image bytes without a public image host', async () => {
  const source=fs.readFileSync(new URL('../../backend/al1s-backend/al1s/bot_image_search/vendor/engine.mjs',import.meta.url),'utf8');
  const begin=source.indexOf('export async function browserImageSearch('),end=source.indexOf('export async function reverseSearch(',begin);
  const temporary=fs.mkdtempSync(path.join(os.tmpdir(),'al1s-image-upload-'));
  const uploads=[];
  try {
    const upload=vm.runInNewContext(source.slice(begin,end).replace('export ','')+'\n browserImageSearch',{
      path,os:{tmpdir:()=>temporary},fs,hostOf:value=>new URL(value).hostname,
      browserResultExpression:engine.browserResultExpression,
      browserFileUploadHtml:async options=>{ uploads.push({url:options.startUrl,body:fs.readFileSync(options.filePath).toString()});return {data:{rows:[{url:'https://example.test/match',title:'source'}]}}; },
    });
    for(const name of ['bing','yandex','baidu'])assert.equal((await upload(name,Buffer.from('fixture-image'),'image/png')).length,1);
    assert.equal(uploads.length,3);assert.ok(uploads.every(item=>item.body==='fixture-image'));
    assert.deepEqual(fs.readdirSync(temporary),[]);
  } finally {fs.rmSync(temporary,{recursive:true,force:true});}
});

test('framework runs network engines together and reuses the serial browser path', async () => {
  const source=fs.readFileSync(new URL('../../backend/al1s-backend/al1s/bot_image_search/vendor/engine.mjs',import.meta.url),'utf8');
  const begin=source.indexOf('export async function reverseSearch('), end=source.indexOf('\nconst PLATFORM_RULES',begin);
  let activeNetwork=0,maximum=0,activeBrowser=0;
  const browserStarts=[];
  const run=async(name,browser)=>{
    if(browser){activeBrowser++;browserStarts.push(name);assert.equal(activeBrowser,1);}
    else {activeNetwork++;maximum=Math.max(maximum,activeNetwork);}
    try {await new Promise(resolve=>setTimeout(resolve,10));if(name==='iqdb')throw Error('HTTP 429');return [{sourceUrl:'https://example.test/'+name}];}
    finally {if(browser)activeBrowser--;else activeNetwork--;}
  };
  const reverse=vm.runInNewContext(source.slice(begin,end).replace('export ','')+'\nreverseSearch',{
    setBrowserProxy:()=>{},ENGINE_IDS:['saucenao','iqdb','tracemoe','lens','google','baidu','bing','yandex'],
    BROWSER_ENGINES:new Set(['google']),saucenaoSearch:()=>run('saucenao',false),
    iqdbSearch:()=>run('iqdb',false),tracemoeSearch:()=>run('tracemoe',false),
    googleLensSearch:()=>run('lens',true),browserImageSearch:name=>run(name,true),
    sleep:async()=>{},Date,Promise,
  });
  const result=await reverse(Buffer.from('fixture'),'image/png',{engines:['saucenao','iqdb','tracemoe','lens','baidu','bing','yandex','google'],timeoutMs:50});
  assert.equal(maximum,3);assert.deepEqual(browserStarts,['lens','baidu','bing','yandex']);
  assert.equal(result.failures.length,1);assert.equal(result.candidates.length,7);
});

test('runner keeps plugin text, strips private links and no longer invokes a supplement', () => {
  const vendor=fileURLToPath(new URL('../../backend/al1s-backend/al1s/bot_image_search/vendor/',import.meta.url));
  const temporary=fs.mkdtempSync(path.join(os.tmpdir(),'al1s-image-framework-'));
  try {
    fs.copyFileSync(path.join(vendor,'runner.mjs'),path.join(temporary,'runner.mjs'));
    fs.copyFileSync(path.join(vendor,'safe-fetch.mjs'),path.join(temporary,'safe-fetch.mjs'));
    const realEngine=pathToFileURL(path.join(vendor,'engine.mjs')).href;
    fs.writeFileSync(path.join(temporary,'engine.mjs'),
      "export {closeBrowser,extractAccounts,formatReply,ENGINE_LABELS} from "+JSON.stringify(realEngine)+";\n"+
      "export const reverseSearch=async()=>({candidates:[{title:'白糖',sourceUrl:'https://x.com/example/status/12345',engine:'lens'},{sourceUrl:'https://127.0.0.1/private',engine:'lens'}],enginesUsed:['lens'],failures:[]});");
    const result=JSON.parse(execFileSync(process.execPath,[path.join(temporary,'runner.mjs')],{
      input:JSON.stringify({image:'AA==',mime_type:'image/png',engines:['lens'],max_results:3}),
      env:{...process.env,HTTPS_PROXY:'',HTTP_PROXY:''},timeout:5000,
    }).toString());
    assert.match(result.text,/🎯 \*\*鱼鱼找鸡结果\*\*/);
    assert.match(result.text,/🌐 平台：Twitter/);
    assert.match(result.text,/👤 名字：白糖/);
    assert.match(result.text,/🆔 账号：@example · https:\/\/x.com\/example/);
    assert.ok(!JSON.stringify(result).includes('127.0.0.1'));
    assert.ok(!('supplement' in result));
  } finally {fs.rmSync(temporary,{recursive:true,force:true});}
});
