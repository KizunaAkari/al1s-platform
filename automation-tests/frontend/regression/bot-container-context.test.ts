import { flushPromises, mount } from '@vue/test-utils'
import { ElButton, ElMessageBox } from 'element-plus'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { defineComponent, h, ref } from 'vue'
import BotContainers from '@product/modules/bots/BotContainers.vue'
import BotStatusBar from '@product/modules/bots/BotStatusBar.vue'
import type { BotContainerState } from '@product/modules/bots/bot-console-model'
const api = vi.hoisted(() => ({ get: vi.fn(), post: vi.fn() }))
vi.mock('@product/shared/api/client', () => ({ apiClient: api }))
const running = { running: true, status: 'running', health: 'healthy', revision: 'r1', started_at: null }
let wrapper: ReturnType<typeof mount> | undefined
beforeEach(() => { vi.resetAllMocks(); api.get.mockResolvedValue({ data: running }) })
afterEach(() => { wrapper?.unmount(); wrapper = undefined; vi.restoreAllMocks() })
async function view() {
  wrapper = mount(BotContainers, { props: { alias: 'qq', showOnline: false } })
  await flushPromises()
  return wrapper
}
function stop(page: ReturnType<typeof mount>) { return page.findAllComponents(ElButton).find(button => button.text() === '停止')! }

it.each([
  ['qq', '停止', 250_000],
  ['qq', '重启', 250_000],
  ['qq', '启动', 85_000],
  ['discord', '停止', 85_000],
] as const)('shutdown budget: %s %s keeps its timeout boundary', async (alias, label, timeout) => {
  vi.spyOn(ElMessageBox, 'confirm').mockResolvedValue('confirm' as never)
  api.post.mockResolvedValue({ data: running })
  wrapper = mount(BotContainers, { props: { alias, showOnline: false } })
  await flushPromises()
  await wrapper.findAllComponents(ElButton).find(button => button.text() === label)!.trigger('click')
  await flushPromises()
  expect(api.post).toHaveBeenCalledTimes(1)
  expect(api.post.mock.calls[0]?.[2]).toEqual({ timeout })
  expect(api.get.mock.calls[0]?.[1]).toEqual({ timeout: 85_000 })
})

it('shutdown budget: a slow QQ exit stays pending without a second command', async () => {
  vi.spyOn(ElMessageBox, 'confirm').mockResolvedValue('confirm' as never)
  let finish!: (value: unknown) => void
  api.post.mockImplementation((_url, _body, options) => {
    if (options.timeout <= 140_000) return Promise.reject(new Error('synthetic client timeout'))
    return new Promise(resolve => { finish = resolve })
  })
  const page = await view()
  await stop(page).trigger('click')
  await flushPromises()
  expect(stop(page).props('disabled')).toBe(true)
  expect(page.find('.bot-warning').exists()).toBe(false)
  expect(api.post).toHaveBeenCalledTimes(1)
  finish({ data: { ...running, running: false, status: 'exited' } })
  await flushPromises()
  expect(page.emitted('state')?.at(-1)?.[0]).toMatchObject({ alias: 'qq', state: { running: false } })
  expect(api.post).toHaveBeenCalledTimes(1)
})

it('colors container and health values independently for confirmed, abnormal, and unknown states', async () => {
  const style = document.createElement('style')
  style.textContent = readFileSync('src/modules/bots/bot-console.css', 'utf8')
  document.head.append(style)
  const host = document.createElement('div')
  host.className = 'bot-console'
  document.body.append(host)
  try {
    const status = mount(BotStatusBar, {
      props: { kind: 'qq', services: [], serviceId: null, containerState: null }, attachTo: host,
    })
    wrapper = status
    const tones = { good: '#16a36a', bad: '#bd3838' }
    const check = async (state: BotContainerState | null, labels: string[], expected: (keyof typeof tones | null)[]) => {
      await status.setProps({ containerState: state })
      const values = status.findAll('.bot-console-container-facts b')
      expect(values.map(value => value.text())).toEqual(labels)
      values.forEach((value, index) => {
        const tone = expected[index]
        expect(value.classes()).toEqual(tone ? [tone] : [])
        if (tone) expect(getComputedStyle(value.element).color).toBe(tones[tone])
      })
    }
    await check(null, ['未知', '未知'], [null, null])
    await check(running, ['运行中', '正常'], ['good', 'good'])
    await check({ ...running, running: false, status: 'exited', health: 'unhealthy' }, ['已停止', '异常'], [null, 'bad'])
    await check({ ...running, status: 'restarting', health: 'starting' }, ['重启中', '检查中'], ['good', null])
    await check({ ...running, health: 'not_configured' }, ['运行中', '未配置'], ['good', null])
    await check({ ...running, health: 'unknown' }, ['运行中', '未知'], ['good', null])
    document.documentElement.classList.add('dark')
    await check(null, ['未知', '未知'], [null, null])
    await check({ ...running, health: 'unhealthy' }, ['运行中', '异常'], ['good', 'bad'])
  } finally {
    document.documentElement.classList.remove('dark')
    style.remove()
    host.remove()
  }
})

it('does not act on a different target after the platform changes during confirmation', async () => {
  let confirm!: (value: never) => void
  vi.spyOn(ElMessageBox, 'confirm').mockReturnValue(new Promise(resolve => { confirm = resolve }))
  const page = await view()
  await stop(page).trigger('click')
  await page.setProps({ alias: 'discord' })
  await flushPromises()
  confirm('confirm' as never)
  await flushPromises()
  expect(api.post).not.toHaveBeenCalled()
})

it('ignores an old operation result after another platform has loaded', async () => {
  let complete!: (value: unknown) => void
  vi.spyOn(ElMessageBox, 'confirm').mockResolvedValue('confirm' as never)
  api.post.mockReturnValue(new Promise(resolve => { complete = resolve }))
  const alias = ref<'qq' | 'discord'>('qq')
  const state = ref<BotContainerState | null>(null)
  wrapper = mount(defineComponent({ setup: () => () => [
    h(BotStatusBar, { kind: alias.value, services: [], serviceId: null, containerState: state.value }),
    h(BotContainers, { alias: alias.value, showOnline: false, onState: value => { state.value = value.state } }),
  ] }))
  await flushPromises()
  const page = wrapper.getComponent(BotContainers)
  await stop(page).trigger('click')
  await flushPromises()
  expect(api.post).toHaveBeenCalledWith('/bots/containers/qq', { action: 'stop', revision: 'r1' }, expect.any(Object))
  alias.value = 'discord'
  await flushPromises()
  complete({ data: { ...running, running: false, status: 'exited', revision: 'old-result' } })
  await flushPromises()
  expect(wrapper.getComponent(BotStatusBar).findAll('.bot-console-container-facts b').map(value => value.text()))
    .toEqual(['运行中', '正常'])
  expect(page.emitted('state')?.at(-1)?.[0]).toEqual({ alias: 'discord', state: running })
})

it('does not publish a late status read from the previous platform', async () => {
  let complete!: (value: unknown) => void
  api.get.mockReturnValueOnce(new Promise(resolve => { complete = resolve })).mockResolvedValue({ data: running })
  wrapper = mount(BotContainers, { props: { alias: 'qq', showOnline: false } })
  await wrapper.setProps({ alias: 'discord' })
  await flushPromises()
  complete({ data: { ...running, running: false, status: 'exited' } })
  await flushPromises()
  expect(wrapper.emitted('state')?.at(-1)?.[0]).toEqual({ alias: 'discord', state: running })
})
