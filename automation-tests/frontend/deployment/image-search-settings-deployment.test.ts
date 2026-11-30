import fs from 'node:fs'
import ts from 'typescript'
import * as Vue from 'vue'
import { flushPromises, mount } from '@vue/test-utils'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { ElButton, ElMessageBox } from 'element-plus'
import Settings from '@product/modules/bots/image-search/ImageSearchSettings.vue'
import { navigateBotTabs } from '@product/modules/bots/bot-console-model'

const api = vi.hoisted(() => ({ fetch: vi.fn(), save: vi.fn(), test: vi.fn() }))
vi.mock('@product/shared/api/bot-image-search', () => ({
  fetchImageSearchSettings: api.fetch, saveImageSearchSettings: api.save, testImageSearchEngine: api.test,
}))
const extraCommands = { iqdb: [], baidu: [], bing: [], yandex: [], google: [] }
const extraFlags = { iqdb_enabled: false, baidu_enabled: false, bing_enabled: false, yandex_enabled: false, google_enabled: false }
const initial = { ...extraFlags, enabled: true, allow_private: false, event_ws_url: 'ws://bot.test:3001',
  lens_enabled: false, saucenao_enabled: true, tracemoe_enabled: true, strict_consensus: true,
  max_results: 3, cooldown_seconds: 30, groups: ['12345678'], row_version: 3, connection: 'connected',
  commands: { ...extraCommands, lens: ['/搜图', '/鱼鱼找鸡'], saucenao: ['/搜图', '/鱼鱼找鸡'], tracemoe: ['/搜图', '/鱼鱼找鸡'] } }
let wrapper: ReturnType<typeof mount>
const dialogStub = { props: ['modelValue'], template: '<div v-if="modelValue" data-engine-dialog><slot/><footer data-editor-footer><slot name="footer"/></footer></div>' }
const drawerStub = { props: ['modelValue'], template: '<div v-if="modelValue" data-search-test><slot/></div>' }
const stubs = { ElDialog: dialogStub, ElDrawer: drawerStub }

beforeEach(() => {
  vi.resetAllMocks()
  api.fetch.mockResolvedValue(structuredClone(initial))
  api.save.mockImplementation(async (_service, value) => ({ ...value, row_version: 4 }))
  Object.defineProperty(URL, 'createObjectURL', { configurable: true, value: vi.fn(() => 'blob:test') })
  Object.defineProperty(URL, 'revokeObjectURL', { configurable: true, value: vi.fn() })
})
afterEach(() => { wrapper?.unmount() })

async function view() {
  wrapper = mount(Settings, { props: { serviceId: 'qq-test' }, global: { stubs }, attachTo: document.body })
  await flushPromises()
  return wrapper
}

async function edit(name: string) {
  const row = wrapper.findAll('.image-search-engine').find(item => item.text().includes(name))!
  await row.findAll('button').find(button => button.text() === '编辑')!.trigger('click')
}
async function saveEditor() {
  await wrapper.findAll('[data-editor-footer] button').find(button => button.text() === '保存')!.trigger('click')
  await flushPromises()
}

it('places search engines only in the right-hand search tab', async () => {
  const page = await view()
  const tabs = page.findAll('[role="tab"]')
  expect(tabs.map(tab => tab.text())).toEqual(['通用设置', '搜索配置'])
  expect(page.get('#image-search-panel-general').isVisible()).toBe(true)
  expect(page.get('#image-search-panel-general').text()).not.toContain('Google Lens')
  expect(page.get('#image-search-panel-search').isVisible()).toBe(false)
  await tabs[1]!.trigger('click')
  expect(tabs[1]!.attributes('aria-selected')).toBe('true')
  expect(page.get('#image-search-panel-general').isVisible()).toBe(false)
  expect(page.get('#image-search-panel-search').isVisible()).toBe(true)
  for (const name of ['Google Lens', 'SauceNAO', 'trace.moe']) {
    expect(page.get('#image-search-panel-search').text()).toContain(name)
  }
  expect(page.get('#image-search-panel-search').find('textarea').exists()).toBe(false)
  expect(page.get('#image-search-panel-search').find('input:not([type=checkbox])').exists()).toBe(false)
  expect(api.save).not.toHaveBeenCalled()
  expect(api.fetch).toHaveBeenCalledTimes(1)
})

it('preserves unsaved general settings while saving engine changes', async () => {
  const page = await view()
  await page.get('#image-search-panel-general input[type="number"]').setValue(45)
  await page.get('#image-search-tab-search').trigger('click')
  await edit('SauceNAO')
  await page.get('textarea[aria-label="触发词"]').setValue('/查图')
  await saveEditor()
  expect(api.save).toHaveBeenLastCalledWith('qq-test', expect.objectContaining({ cooldown_seconds: 30 }), 3, expect.any(String))
  await page.get('#image-search-tab-general').trigger('click')
  expect((page.get('#image-search-panel-general input[type="number"]').element as HTMLInputElement).value).toBe('45')
  expect(page.get('.image-search-summary').text()).toContain('QQ 事件已连接')
  await page.get('form').trigger('submit')
  await flushPromises()
  expect(api.save).toHaveBeenCalledTimes(2)
  expect(api.save).toHaveBeenLastCalledWith('qq-test', expect.objectContaining({ cooldown_seconds: 45, max_results: 3,
    lens_enabled: false, saucenao_enabled: true, tracemoe_enabled: true, groups: ['12345678'],
    commands: expect.objectContaining({ saucenao: ['/查图'] }) }), 4, expect.any(String))
  expect(page.text()).toContain('设置已保存。')
})

it('supports arrow keys and restores the selected tab focus', async () => {
  const page = await view()
  const general = page.get('#image-search-tab-general')
  ;(general.element as HTMLButtonElement).focus()
  await general.trigger('keydown', { key: 'ArrowRight' })
  expect(page.get('#image-search-tab-search').attributes('tabindex')).toBe('0')
  expect(document.activeElement).toBe(page.get('#image-search-tab-search').element)
  await page.get('#image-search-tab-search').trigger('keydown', { key: 'Home' })
  expect(general.attributes('aria-selected')).toBe('true')
  expect(document.activeElement).toBe(general.element)
})

it('reports invalid values from the hidden panel without saving', async () => {
  const page = await view()
  await page.get('#image-search-panel-general input[max="10"]').setValue(11)
  await page.get('#image-search-tab-search').trigger('click')
  expect(page.get('form').attributes()).toHaveProperty('novalidate')
  await page.get('form').trigger('submit')
  await flushPromises()
  expect(api.save).not.toHaveBeenCalled()
  expect(page.get('[role="alert"]').text()).toContain('结果数量为 1–10 条')
})

it('saves a shared trigger for both engines without enabling Lens', async () => {
  const page = await view()
  await page.get('#image-search-tab-search').trigger('click')
  await edit('SauceNAO')
  expect(page.find('.image-search-save').exists()).toBe(false)
  await page.get('textarea[aria-label="触发词"]').setValue('/查图\n/搜图')
  await saveEditor()
  await edit('trace.moe')
  await page.get('textarea[aria-label="触发词"]').setValue('/查图')
  await saveEditor()
  expect(api.save).toHaveBeenLastCalledWith('qq-test', expect.objectContaining({ lens_enabled: false,
    commands: { ...extraCommands, lens: ['/搜图', '/鱼鱼找鸡'], saucenao: ['/查图', '/搜图'], tracemoe: ['/查图'] } }), 4, expect.any(String))
})

it('requires a command for each enabled engine and preserves invalid drafts', async () => {
  const page = await view()
  await page.get('#image-search-tab-search').trigger('click')
  await edit('SauceNAO')
  await page.get('textarea[aria-label="触发词"]').setValue('')
  await saveEditor()
  expect(api.save).not.toHaveBeenCalled()
  expect(page.get('[role="alert"]').text()).toContain('至少填写一条')
  await page.get('textarea[aria-label="触发词"]').setValue('普通聊天')
  await saveEditor()
  expect(page.get('[role="alert"]').text()).toContain('指令须以 / 开头')
})

it('adds only the selected engine to a new empty configuration', async () => {
  api.fetch.mockResolvedValue({ ...initial, enabled: false, lens_enabled: false, saucenao_enabled: false,
    tracemoe_enabled: false, row_version: 0, commands: { lens: [], saucenao: [], tracemoe: [] } })
  const page = await view()
  await page.get('#image-search-tab-search').trigger('click')
  expect(page.findAll('.image-search-engine')).toHaveLength(0)
  await page.findAll('button').find(item => item.text() === '添加搜索引擎')!.trigger('click')
  await page.get('[data-engine-dialog] select').setValue('saucenao')
  await page.get('textarea[aria-label="触发词"]').setValue('/找图')
  await saveEditor()
  expect(page.findAll('.image-search-engine')).toHaveLength(1)
  expect(api.save).toHaveBeenCalledWith('qq-test', expect.objectContaining({ enabled: false, saucenao_enabled: true,
    lens_enabled: false, commands: { ...extraCommands, lens: [], saucenao: ['/找图'], tracemoe: [] } }), 0, expect.any(String))
})

it('disables global search when the last enabled engine is switched off', async () => {
  api.fetch.mockResolvedValue({ ...initial, tracemoe_enabled: false })
  const page = await view()
  await page.get('#image-search-tab-search').trigger('click')
  await page.get('input[aria-label="启用 SauceNAO"]').setValue(false)
  await flushPromises()
  expect(api.save).toHaveBeenCalledWith('qq-test', expect.objectContaining({ enabled: false, saucenao_enabled: false }), 3, expect.any(String))
  await page.get('#image-search-tab-general').trigger('click')
  expect((page.get('#image-search-panel-general input[type="checkbox"]').element as HTMLInputElement).checked).toBe(false)
})

it.each(['iqdb', 'baidu', 'bing', 'yandex', 'google'])('adds %s without altering the three existing engines', async (engine) => {
  const page = await view()
  await page.get('#image-search-tab-search').trigger('click')
  await page.findAll('button').find(item => item.text() === '添加搜索引擎')!.trigger('click')
  expect(page.findAll('[data-engine-dialog] option').map(item => item.attributes('value'))).toEqual(['iqdb', 'baidu', 'bing', 'yandex', 'google'])
  await page.get('[data-engine-dialog] select').setValue(engine)
  await page.get('textarea[aria-label="触发词"]').setValue('/新搜图')
  await saveEditor()
  expect(api.save).toHaveBeenCalledWith('qq-test', expect.objectContaining({ enabled: true, lens_enabled: false,
    saucenao_enabled: true, tracemoe_enabled: true, [engine + '_enabled']: true,
    commands: { ...initial.commands, [engine]: ['/新搜图'] } }), 3, expect.any(String))
  expect(page.findAll('.image-search-engine')).toHaveLength(4)
})

it('shows test results without saving settings or searching before submission', async () => {
  api.test.mockResolvedValue({ text: '🎯 **鱼鱼找鸡结果**\n\n🌐 平台：Twitter\n👤 名字：示例\n🆔 账号：@example · https://x.com/example', accounts: [], sources: [{ title: '匹配来源', url: 'https://example.test/result', similarity: 0.95, engine: 'saucenao' }], failures: [], completed: ['saucenao'] })
  const page = await view()
  await page.get('#image-search-tab-search').trigger('click')
  const row = page.findAll('.image-search-engine').find(item => item.text().includes('SauceNAO'))!
  await row.findAll('button').find(item => item.text() === '测试')!.trigger('click')
  const file = new File(['test'], 'test.png', { type: 'image/png' })
  Object.defineProperty(page.get('input[type="file"]').element, 'files', { value: [file], configurable: true })
  await page.get('input[type="file"]').trigger('change')
  expect(api.test).not.toHaveBeenCalled()
  await page.findAll('[data-search-test] button').find(item => item.text() === '开始测试')!.trigger('click')
  await flushPromises()
  expect(page.get('[data-plugin-reply]').text()).toContain('🎯 **鱼鱼找鸡结果**')
  expect(api.test).toHaveBeenCalledWith('qq-test', 'saucenao', file)
  expect(page.get('[data-search-test]').text()).toContain('相似度 95.0%')
  expect(page.get('[data-search-test] a').attributes('href')).toBe('https://example.test/result')
  expect(api.save).not.toHaveBeenCalled()
})

it('removes only the selected engine after confirmation', async () => {
  const confirm = vi.spyOn(ElMessageBox, 'confirm').mockResolvedValue('confirm' as Awaited<ReturnType<typeof ElMessageBox.confirm>>)
  try {
    const page = await view()
    await page.get('#image-search-tab-search').trigger('click')
    const row = page.findAll('.image-search-engine').find(item => item.text().includes('SauceNAO'))!
    await row.findAll('button').find(item => item.text() === '删除')!.trigger('click')
    await flushPromises()
    expect(confirm).toHaveBeenCalledOnce()
    expect(api.save).toHaveBeenCalledWith('qq-test', expect.objectContaining({ enabled: true, saucenao_enabled: false,
      commands: { ...extraCommands, lens: initial.commands.lens, saucenao: [], tracemoe: initial.commands.tracemoe } }), 3, expect.any(String))
    expect(page.findAll('.image-search-engine')).toHaveLength(2)
  } finally { confirm.mockRestore() }
})

it('keeps the editor and saved configuration when a version conflict occurs', async () => {
  api.save.mockRejectedValue(new Error('image_search_settings_conflict'))
  const page = await view()
  await page.get('#image-search-tab-search').trigger('click')
  await edit('SauceNAO')
  await page.get('textarea[aria-label="触发词"]').setValue('/新词')
  await saveEditor()
  expect(page.get('[data-engine-dialog] [role="alert"]').text()).toContain('其他页面修改')
  expect(page.get('#image-search-panel-search').text()).not.toContain('/新词')
  expect((page.get('textarea[aria-label="触发词"]').element as HTMLTextAreaElement).value).toBe('/新词')
})

it.skipIf(!process.env.AL1S_IMAGE_SEARCH_BUNDLE)('evaluates the packaged module in its actual declaration order', () => {
  const text = fs.readFileSync(process.env.AL1S_IMAGE_SEARCH_BUNDLE!, 'utf8')
  const tree = ts.createSourceFile('live.js', text, ts.ScriptTarget.Latest, true)
  const edits: Array<[number, number, string]> = []
  for (const node of tree.statements) {
    if (ts.isImportDeclaration(node)) {
      const names: string[] = []
      if (node.importClause?.name) names.push(node.importClause.name.text)
      const bindings = node.importClause?.namedBindings
      if (bindings && ts.isNamedImports(bindings)) names.push(...bindings.elements.map(item => item.name.text))
      if (bindings && ts.isNamespaceImport(bindings)) names.push(bindings.name.text)
      edits.push([node.getStart(tree), node.end, names.map(name => `const ${name}=stub;`).join('')])
    } else if (ts.isExportDeclaration(node) || ts.isExportAssignment(node)) edits.push([node.getStart(tree), node.end, ''])
  }
  let source = text
  for (const [start, end, replacement] of edits.reverse()) source = source.slice(0, start) + replacement + source.slice(end)
  const stub: unknown = new Proxy(() => stub, { get: () => stub, apply: () => stub })
  expect(() => new Function('stub', source)(stub)).not.toThrow()
})

it.skipIf(!process.env.AL1S_IMAGE_SEARCH_BUNDLE)('runs the packaged component with the production Vue bindings', async () => {
  const text = fs.readFileSync(process.env.AL1S_IMAGE_SEARCH_BUNDLE!, 'utf8')
  const tree = ts.createSourceFile('live.js', text, ts.ScriptTarget.Latest, true)
  let initializer = ''
  function visit(node: ts.Node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(tree) === 'imageSearchComponent' && node.initializer) {
      initializer = node.initializer.getText(tree)
    }
    ts.forEachChild(node, visit)
  }
  visit(tree)
  expect(initializer, 'packaged image search component').not.toBe('')
  const client = { get: vi.fn().mockImplementation(async url => ({ data: String(url).endsWith('/frame')
    ? { frame: 'c3ludGhldGlj', domain: 'accounts.google.com', allowed: true } : structuredClone(initial) })),
    post: vi.fn().mockImplementation(async url => ({ data: String(url).endsWith('/google-login') ? { session_id: 'session-1' } : { saved: true } })),
    delete: vi.fn().mockResolvedValue({ data: { closed: true } }),
    put: vi.fn().mockImplementation(async (_url, value) => ({ data: { ...value, row_version: 4 } })) }
  const bindings = { xe: Vue.defineComponent, e: Vue.createElementVNode, u: Vue.toDisplayString,
    l: Vue.openBlock, s: Vue.createElementBlock, I: Vue.createCommentVNode, Fe: Vue.vModelCheckbox,
    T: Vue.withDirectives, oe: Vue.vModelText, be: Vue.renderList, pe: Vue.Fragment,
    B: Vue.createTextVNode, ft: Vue.withModifiers, pt: Vue.withKeys, le: Vue.computed,
    Be: Vue.onBeforeUnmount, Re: Vue.onMounted, b: Vue.ref, se: Vue.unref, _e: Vue.vShow,
    we: Vue.normalizeClass, Me: navigateBotTabs, ce: client, ke: Vue.createBlock, qe: Vue.withCtx,
    ie: Vue.createVNode, Ce: Vue.vModelSelect, Se: ElButton, drawingDialog: dialogStub, vl: drawerStub, dl: ElMessageBox }
  const component = new Function(...Object.keys(bindings), `return (${initializer})`)(...Object.values(bindings))
  wrapper = mount(component, { props: { serviceId: 'qq-test' }, attachTo: document.body })
  await flushPromises()
  expect(wrapper.get('#image-search-tab-search').text()).toBe('搜索配置')
  await wrapper.get('#image-search-tab-general').trigger('keydown', { key: 'ArrowRight' })
  expect(wrapper.get('#image-search-panel-search').isVisible()).toBe(true)
  await edit('SauceNAO')
  await wrapper.get('textarea[aria-label="触发词"]').setValue('/查图')
  await saveEditor()
  await edit('trace.moe')
  await wrapper.get('textarea[aria-label="触发词"]').setValue('/查图')
  await saveEditor()
  expect(client.put).toHaveBeenLastCalledWith('/bots/ai/image-search/qq-test/settings',
    expect.objectContaining({ lens_enabled: false, commands: {
      ...extraCommands, lens: ['/搜图', '/鱼鱼找鸡'], saucenao: ['/查图'], tracemoe: ['/查图'],
    } }), { headers: { 'If-Match': '4', 'Idempotency-Key': expect.any(String) } })
  expect(wrapper.text()).toContain('设置已保存。')
  await edit('Google Lens')
  await wrapper.findAll('button').find(button => button.text() === 'Google 登录')!.trigger('click')
  await flushPromises()
  expect(wrapper.get('.image-search-google').text()).toContain('accounts.google.com')
  await wrapper.findAll('button').find(button => button.text() === '保存 Cookie')!.trigger('click')
  await flushPromises()
  expect(client.post).toHaveBeenCalledWith('/bots/ai/image-search/qq-test/google-login/session-1/save', {}, { timeout: 40000 })
})

it('removes model, supplement, cookie and login controls from both settings tabs', async () => {
  const page=await view()
  for (const tab of page.findAll('[role="tab"]')) { await tab.trigger('click'); expect(page.text()).not.toMatch(/AI 补充搜索|配置模型|清除 Cookie|Google 登录/) }
  await edit('Google Lens')
  expect(page.text()).not.toContain('Google 登录')
  expect(api.fetch).toHaveBeenCalledTimes(1)
})
