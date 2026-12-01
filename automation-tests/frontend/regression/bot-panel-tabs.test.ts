import { enableAutoUnmount, mount, shallowMount } from '@vue/test-utils'
import { afterEach, expect, it, vi } from 'vitest'
import { nextTick } from 'vue'
import BotInteractionTabs from '@product/modules/bots/BotInteractionTabs.vue'
import BotManagement from '@product/modules/bots/BotManagement.vue'
import BotNavigation from '@product/modules/bots/BotNavigation.vue'
import AiSettings from '@product/modules/bots/ai/AiSettings.vue'
import AiDrawingSettings from '@product/modules/bots/drawing/AiDrawingSettings.vue'
import ImageSearchSettings from '@product/modules/bots/image-search/ImageSearchSettings.vue'

vi.mock('@product/shared/api/client', () => ({
  apiClient: { get: vi.fn().mockRejectedValue(new Error('Offline fixture')) },
}))

enableAutoUnmount(afterEach)

it('uses the shared secondary tab style in every QQ feature panel', async () => {
  const interaction = mount(BotInteractionTabs, { props: { modelValue: 'settings' } })
  const chat = shallowMount(AiSettings, { props: { serviceId: 'qq' } })
  const drawing = shallowMount(AiDrawingSettings, { props: { serviceId: 'qq', active: false } })
  const search = shallowMount(ImageSearchSettings, { props: { serviceId: 'qq', active: false } })
  const management = shallowMount(BotManagement)

  management.getComponent(BotNavigation).vm.$emit('select', 'quant')
  await nextTick()
  const trading = management.get('[aria-label="模拟交易引擎"]')

  for (const tabs of [interaction.get('[role="tablist"]'), chat.get('[role="tablist"]'),
    drawing.get('[role="tablist"]'), search.get('[role="tablist"]'), trading]) {
    expect(tabs.classes(), tabs.attributes('aria-label')).toContain('bot-section-tabs')
  }
})

it('keeps the drawing tab labels, selection, focus and associated panel', async () => {
  const drawing = mount(AiDrawingSettings, { props: { serviceId: 'qq', active: false }, attachTo: document.body })
  const tabs = drawing.get('[role="tablist"]')
  expect(tabs.findAll('[role="tab"]').map(tab => tab.text())).toEqual(['通用设置', '工作流', '群聊配置', '任务与资源'])

  const selected = tabs.get('[aria-selected="true"]')
  expect(selected.text()).toBe('通用设置')
  await selected.trigger('keydown', { key: 'ArrowRight' })
  const workflow = tabs.get('[aria-selected="true"]')
  expect(workflow.text()).toBe('工作流')
  expect(workflow.element).toBe(document.activeElement)
  expect(drawing.get(`#${workflow.attributes('aria-controls')}`).isVisible()).toBe(true)
})

it('reveals the keyboard-selected drawing tab when the tablist overflows', async () => {
  const drawing = mount(AiDrawingSettings, { props: { serviceId: 'qq', active: false }, attachTo: document.body })
  const tabs = drawing.get('[role="tablist"]')
  Object.defineProperties(tabs.element, { clientWidth: { value: 300 }, scrollWidth: { value: 360 } })
  const last = tabs.get('[data-drawing-tab="tasks"]')
  const reveal = vi.spyOn(last.element, 'scrollIntoView')

  await tabs.get('[aria-selected="true"]').trigger('keydown', { key: 'End' })
  expect(last.attributes('aria-selected')).toBe('true')
  expect(reveal).toHaveBeenCalledWith({ block: 'nearest', inline: 'nearest' })
})
