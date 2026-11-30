import axios, { AxiosError, type InternalAxiosRequestConfig } from 'axios'
import { readFileSync } from 'node:fs'
import { flushPromises, mount } from '@vue/test-utils'
import { createPinia } from 'pinia'
import { defineComponent, h, onBeforeUnmount } from 'vue'
import * as Vue from 'vue'
import { createMemoryHistory, createRouter, onBeforeRouteLeave, useRoute, useRouter } from 'vue-router'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import ts from 'typescript'

let client: typeof import('@product/shared/api/client')
let wrapper: ReturnType<typeof mount> | undefined

function reply(config: InternalAxiosRequestConfig, status = 200, data: unknown = {}) {
  const response = { config, status, statusText: String(status), headers: {}, data }
  if (status >= 400) throw new AxiosError('synthetic response', undefined, config, undefined, response)
  return response
}

beforeEach(async () => {
  vi.resetModules()
  client = await import('@product/shared/api/client')
})
afterEach(() => {
  wrapper?.unmount()
  wrapper = undefined
  vi.useRealTimers()
  vi.restoreAllMocks()
})

it('session expiry: unmounts guarded polling page, redirects once and preserves return URL', async () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval'] })
  const App = (await import('@product/app/App.vue')).default
  const OnlineStatus = (await import('@product/modules/bots/BotOnlineStatus.vue')).default
  const unloaded = vi.fn()
  const leaveGuard = vi.fn(() => false)
  const PollPage = defineComponent({
    setup() {
      onBeforeRouteLeave(leaveGuard)
      onBeforeUnmount(unloaded)
      return () => h('div', [
        h(OnlineStatus, { serviceId: '12345678-1234-1234-1234-123456789abc' }),
        h(OnlineStatus, { serviceId: '12345678-1234-1234-1234-123456789abd' }),
      ])
    },
  })
  const Empty = defineComponent({ template: '<div>其他页面</div>' })
  const router = createRouter({ history: createMemoryHistory(), routes: [
    { path: '/bots', component: PollPage },
    { path: '/login', component: defineComponent({ template: '<div data-test="login">登录</div>' }) },
    { path: '/:pathMatch(.*)*', component: Empty },
  ] })
  const navigations: string[] = []
  router.afterEach(to => { navigations.push(to.path) })
  const adapter = vi.fn(async config => reply(config, 401, { code: 'admin_login_required' }))
  client.apiClient.defaults.adapter = adapter
  await router.push('/bots?panel=logs#latest')
  wrapper = mount(App, { global: { plugins: [createPinia(), router] } })
  await flushPromises()
  await flushPromises()
  expect(router.currentRoute.value.path).toBe('/login')
  expect(router.currentRoute.value.query.next).toBe('/bots?panel=logs#latest')
  expect(unloaded).toHaveBeenCalledTimes(1)
  expect(leaveGuard).not.toHaveBeenCalled()
  expect(wrapper.findComponent(OnlineStatus).exists()).toBe(false)
  await vi.advanceTimersByTimeAsync(30_000)
  expect(adapter).toHaveBeenCalledTimes(2)
  expect(navigations.filter(path => path === '/login')).toHaveLength(1)
})

it('session expiry: blocks subsequent protected requests but permits a new login', async () => {
  const adapter = vi.fn(async config => config.url === '/auth/login'
    ? reply(config, 200, { authenticated: true })
    : reply(config, 401, { code: 'admin_login_required' }))
  client.apiClient.defaults.adapter = adapter
  await expect(client.apiClient.get('/first')).rejects.toMatchObject({ status: 401 })
  await expect(client.apiClient.get('/poll')).rejects.toMatchObject({ code: 'admin_login_required' })
  expect(adapter).toHaveBeenCalledTimes(1)
  await client.apiClient.post('/auth/login', { password: 'synthetic-password-only' })
  client.apiClient.defaults.adapter = config => Promise.resolve(reply(config, 200, { ready: true }))
  expect((await client.apiClient.get('/after-login')).data).toEqual({ ready: true })
})

it.each([
  [401, 'admin_login_failed'], [401, 'provider_unauthorized'], [403, 'admin_csrf_rejected'], [500, 'backend_error'],
])('session expiry: HTTP %s/%s does not suspend other requests', async (status, code) => {
  let first = true
  const adapter = vi.fn(async config => {
    if (first) { first = false; return reply(config, status, { code }) }
    return reply(config, 200, { ready: true })
  })
  client.apiClient.defaults.adapter = adapter
  await expect(client.apiClient.get('/failing')).rejects.toMatchObject({ status })
  expect((await client.apiClient.get('/following')).data).toEqual({ ready: true })
  expect(adapter).toHaveBeenCalledTimes(2)
})

it('session expiry: ignores old unauthorized responses after a successful login', async () => {
  let stale!: () => void
  client.apiClient.defaults.adapter = config => {
    if (config.url === '/old') return new Promise((_resolve, reject) => {
      stale = () => { try { reply(config, 401, { code: 'admin_login_required' }) } catch (error) { reject(error) } }
    })
    if (config.url === '/auth/login') return Promise.resolve(reply(config, 200, { authenticated: true }))
    if (config.url === '/expired') return Promise.reject(new AxiosError('', undefined, config, undefined,
      { config, status: 401, statusText: '', headers: {}, data: { code: 'admin_login_required' } }))
    return Promise.resolve(reply(config, 200, { ready: true }))
  }
  const old = client.apiClient.get('/old').catch(error => error)
  await flushPromises()
  await expect(client.apiClient.get('/expired')).rejects.toMatchObject({ status: 401 })
  await client.apiClient.post('/auth/login', { password: 'synthetic-password-only' })
  stale()
  await old
  expect((await client.apiClient.get('/current')).data).toEqual({ ready: true })
})

it('session expiry: permits another login after an incorrect password', async () => {
  let attempts = 0
  client.apiClient.defaults.adapter = async config => {
    if (config.url !== '/auth/login') return reply(config, 401, { code: 'admin_login_required' })
    attempts++
    return attempts === 1 ? reply(config, 401, { code: 'admin_login_failed' })
      : reply(config, 200, { authenticated: true })
  }
  await expect(client.apiClient.get('/expired')).rejects.toMatchObject({ code: 'admin_login_required' })
  await expect(client.apiClient.post('/auth/login')).rejects.toMatchObject({ code: 'admin_login_failed' })
  await client.apiClient.post('/auth/login')
  expect(attempts).toBe(2)
  client.apiClient.defaults.adapter = async config => reply(config, 200, { ready: true })
  expect((await client.apiClient.get('/following')).data).toEqual({ ready: true })
})

it('session expiry: a network error does not suspend polling', async () => {
  client.apiClient.defaults.adapter = async config => { throw new AxiosError('offline', undefined, config) }
  await expect(client.apiClient.get('/offline')).rejects.toMatchObject({ code: 'network_error' })
  client.apiClient.defaults.adapter = async config => reply(config, 200, { ready: true })
  expect((await client.apiClient.get('/following')).data).toEqual({ ready: true })
})

it('session expiry: an initial route authentication failure keeps the original target', async () => {
  const App = (await import('@product/app/App.vue')).default
  client.apiClient.defaults.adapter = async config => reply(config, 401, { code: 'admin_login_required' })
  const Empty = defineComponent({ template: '<div>登录</div>' })
  const router = createRouter({ history: createMemoryHistory(), routes: [
    { path: '/bots', component: Empty }, { path: '/login', component: Empty },
  ] })
  router.beforeEach(async to => {
    if (to.path === '/login') return true
    try { await client.apiClient.get('/auth/session'); return true }
    catch { return { path: '/login', query: { next: to.fullPath } } }
  })
  await router.push('/bots?panel=logs')
  wrapper = mount(App, { global: { plugins: [createPinia(), router] } })
  await flushPromises()
  expect(router.currentRoute.value.path).toBe('/login')
  expect(router.currentRoute.value.query.next).toBe('/bots?panel=logs')
})

it.skipIf(!process.env.AL1S_SESSION_BUNDLE)('session expiry: deployed bundle unmounts polling and uses the same auth generation', async () => {
  const text = readFileSync(process.env.AL1S_SESSION_BUNDLE!, 'utf8')
  const start = text.indexOf('const ji=ze.create(')
  const end = text.indexOf('const qf=', start)
  expect(start).toBeGreaterThan(0)
  expect(end).toBeGreaterThan(start)
  const packaged = new Function('ze', 're', 'yo', 'F5', text.slice(start, end)
    + ';return {api:ji,expired:al1sAdminSessionRequired}')(axios, Vue.ref, client.ApiError, client.normalizeApiError)
  const tree = ts.createSourceFile('live.js', text, ts.ScriptTarget.Latest, true)
  let initializer = ''
  function visit(node: ts.Node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(tree) === 'nx' && node.initializer) initializer = node.initializer.getText(tree)
    ts.forEachChild(node, visit)
  }
  visit(tree)
  expect(initializer).toContain('__name:"App"')
  expect(initializer).toContain('al1sAdminSessionRequired.value')
  const Empty = defineComponent({ inheritAttrs: false, setup: (_props, context) => () => context.slots.default?.() })
  const bindings = {
    Q: Vue.defineComponent, qh: () => ({ isDark: false }), OE: useRoute, xE: useRouter, F: Vue.computed,
    re: Vue.ref, we: Vue.watch, Wt: Vue.nextTick, al1sAdminSessionRequired: packaged.expired, ji: packaged.api,
    U5: vi.fn(), b8: { error: vi.fn() }, $a: Empty, t1: Empty, O1: Empty, tu: Empty, H2: Empty, z2: Empty,
    ft: Vue.resolveComponent, O: Vue.unref, H: Vue.openBlock, Ee: Vue.createBlock, ee: Vue.createElementBlock,
    Le: Vue.normalizeClass, Ye: Vue.createCommentVNode, Z: Vue.createElementVNode, pe: Vue.createVNode,
    he: Vue.withCtx, W5: {}, z5: Empty, Qn: Vue.toDisplayString, K5: [], q5: {}, We: Vue.Fragment,
    jd: Vue.renderList, hn: Empty, br: Vue.resolveDynamicComponent, G5: {}, X0: Empty, Q0: Empty, So: Empty,
    Cn: Vue.createTextVNode, k1: Empty, J5: [], Y5: {}, Z5: {}, X5: [], Q5: {}, ex: {}, tx: {}, H5: Empty,
  }
  const App = new Function(...Object.keys(bindings), `return (${initializer})`)(...Object.values(bindings))
  const unloaded = vi.fn()
  const adapter = vi.fn(async config => reply(config, 401, { code: 'admin_login_required' }))
  packaged.api.defaults.adapter = adapter
  const PollPage = defineComponent({ setup() {
    const poll = () => { void packaged.api.get('/status').catch(() => {}) }
    poll()
    const timer = setInterval(poll, 100)
    onBeforeRouteLeave(() => false)
    onBeforeUnmount(() => { clearInterval(timer); unloaded() })
    return () => h('div', '业务页面')
  } })
  const router = createRouter({ history: createMemoryHistory(), routes: [
    { path: '/bots', component: PollPage }, { path: '/login', component: Empty },
    { path: '/:pathMatch(.*)*', component: Empty },
  ] })
  await router.push('/bots?panel=logs')
  wrapper = mount(App, { global: { plugins: [router] } })
  await flushPromises()
  await flushPromises()
  expect(unloaded).toHaveBeenCalledTimes(1)
  expect(router.currentRoute.value.path).toBe('/login')
  expect(router.currentRoute.value.query.next).toBe('/bots?panel=logs')
  await expect(packaged.api.get('/stopped')).rejects.toMatchObject({ code: 'admin_login_required' })
  expect(adapter).toHaveBeenCalledTimes(1)
})
