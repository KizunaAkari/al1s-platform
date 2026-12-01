import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import AiDrawingSettings from '@product/modules/bots/drawing/AiDrawingSettings.vue'
import BotSectionContent from '@product/modules/bots/BotSectionContent.vue'

const api = vi.hoisted(() => ({
  fetchDrawingSettings: vi.fn(), fetchDrawingPresets: vi.fn(), fetchDrawingGroups: vi.fn(),
  fetchDrawingResources: vi.fn(), fetchDrawingTasks: vi.fn(), fetchDrawingPromptModels: vi.fn(),
  deleteDrawingPreset: vi.fn(), saveDrawingSettings: vi.fn(),
  cancelDrawingTask: vi.fn(), checkDrawingPreset: vi.fn(), fetchDrawingTask: vi.fn(),
  fetchDrawingTaskImage: vi.fn(), saveDrawingPromptModel: vi.fn(), activateDrawingPromptModel: vi.fn(),
  deleteDrawingPromptModel: vi.fn(), testDrawingPromptModel: vi.fn(), deleteDrawingTasks: vi.fn(),
  previewDrawingPreset: vi.fn(), releaseDrawingResources: vi.fn(), retryDrawingSend: vi.fn(),
  saveDrawingGroup: vi.fn(), fetchDrawingLoras: vi.fn(), fetchDrawingPreset: vi.fn(),
  fetchDrawingOnlinePreset: vi.fn(), saveDrawingPreset: vi.fn(), saveDrawingOnlinePreset: vi.fn(),
}))
vi.mock('@product/shared/api/bot-drawing', () => api)

enableAutoUnmount(afterEach)
afterEach(() => vi.restoreAllMocks())

beforeEach(() => {
  vi.clearAllMocks()
  api.fetchDrawingSettings.mockResolvedValue({ service_id: 'service', enabled: true, keep_drawing_warm: false,
    default_text_preset_id: 'local', default_edit_preset_id: null, default_online_preset_id: 'online',
    row_version: 7, applied_version: 7, resource_configured: true, allow_private: false,
    event_ws_url: 'ws://old', comfy_base_url: 'http://localhost:8188', groups: ['123'] })
  api.fetchDrawingPresets.mockResolvedValue([
    { id: 'local', number: 1, name: '本地预设', kind: 'txt2img', engine: 'comfy', enabled: true,
      revision: 1, row_version: 3, validation_state: 'ready', lora_keys: [] },
    { id: 'online', number: 2, name: '线上预设', kind: 'both', engine: 'openai', enabled: true,
      revision: 1, row_version: 2, validation_state: 'ready', lora_keys: [] },
  ])
  api.fetchDrawingGroups.mockResolvedValue([{ group_id: '123', mode: 'green', restrict_workflows: true,
    allowed_preset_ids: ['local', 'online'], row_version: 1 }])
  api.fetchDrawingResources.mockResolvedValue({ state: 'available' })
  api.fetchDrawingTasks.mockResolvedValue({ items: [], next_after_id: null })
  api.fetchDrawingPromptModels.mockResolvedValue({ items: [], active_id: null, selection_version: 0 })
  api.deleteDrawingPreset.mockResolvedValue({ deleted: true, previous_settings_version: 7, settings_version: 8 })
})

it('keeps the reusable content container and native fieldset behavior', () => {
  const wrapper = mount(BotSectionContent, { props: { as: 'fieldset' }, attrs: { disabled: true },
    slots: { default: '<button>保存</button>' } })
  expect(wrapper.element.tagName).toBe('FIELDSET')
  expect((wrapper.element as HTMLFieldSetElement).disabled).toBe(true)
  expect(wrapper.classes()).toContain('bot-section-content')
  expect(wrapper.get('button').text()).toBe('保存')
})

it('confirms deletion and retains unrelated unsaved settings and group choices', async () => {
  const confirm = vi.spyOn(window, 'confirm').mockReturnValue(false)
  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false } })
  await flushPromises()
  await wrapper.get('[data-drawing-field="event-url"]').setValue('ws://edited')
  await wrapper.get('[data-drawing-tab="workflows"]').trigger('click')
  await wrapper.get('[aria-label="删除工作流 本地预设"]').trigger('click')
  expect(api.deleteDrawingPreset).not.toHaveBeenCalled()

  confirm.mockReturnValue(true)
  await wrapper.get('[aria-label="删除工作流 本地预设"]').trigger('click')
  await flushPromises()
  expect(api.deleteDrawingPreset).toHaveBeenCalledWith('service', 'local', 3, expect.any(String))
  expect(wrapper.find('[aria-label="删除工作流 本地预设"]').exists()).toBe(false)
  expect(wrapper.get('[aria-label="删除工作流 线上预设"]').exists()).toBe(true)
  expect((wrapper.get('[data-drawing-field="event-url"]').element as HTMLInputElement).value).toBe('ws://edited')
  expect((wrapper.get('[data-drawing-field="default-text"]').element as HTMLSelectElement).selectedOptions[0]?.textContent).toBe('请选择')

  await wrapper.get('[data-drawing-tab="groups"]').trigger('click')
  expect(wrapper.find('[data-drawing-allowed="local"]').exists()).toBe(false)
  expect((wrapper.get('[data-drawing-allowed="online"]').element as HTMLInputElement).checked).toBe(true)

  api.saveDrawingSettings.mockRejectedValue(new Error('fixture'))
  await wrapper.get('[data-drawing-action="save-settings"]').trigger('click')
  expect(api.saveDrawingSettings).toHaveBeenCalledWith('service', expect.objectContaining({
    event_ws_url: 'ws://edited', default_text_preset_id: null, default_online_preset_id: 'online',
  }), 8, expect.any(String))
})

it('reuses the deletion operation when an uncertain request is retried', async () => {
  vi.spyOn(window, 'confirm').mockReturnValue(true)
  api.deleteDrawingPreset.mockRejectedValueOnce(new Error('network')).mockResolvedValueOnce({
    deleted: true, previous_settings_version: 7, settings_version: 8,
  })
  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false } })
  await flushPromises()
  await wrapper.get('[data-drawing-tab="workflows"]').trigger('click')
  await wrapper.get('[aria-label="删除工作流 线上预设"]').trigger('click')
  await flushPromises()
  expect(wrapper.get('[role="alert"]').text()).toContain('删除失败')
  await wrapper.get('[aria-label="删除工作流 线上预设"]').trigger('click')
  await flushPromises()
  expect(api.deleteDrawingPreset).toHaveBeenCalledTimes(2)
  expect(api.deleteDrawingPreset.mock.calls[0]![3]).toBe(api.deleteDrawingPreset.mock.calls[1]![3])
  expect(wrapper.find('[aria-label="删除工作流 线上预设"]').exists()).toBe(false)
})
