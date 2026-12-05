import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { afterEach, expect, it, vi } from 'vitest'
import AiDrawingSettings from '@product/modules/bots/drawing/AiDrawingSettings.vue'

const api = vi.hoisted(() => ({
  fetchDrawingSettings: vi.fn(), fetchDrawingPresets: vi.fn(), fetchDrawingGroups: vi.fn(),
  fetchDrawingResources: vi.fn(), fetchDrawingTasks: vi.fn(), fetchDrawingPromptModels: vi.fn(),
  deleteDrawingPreset: vi.fn(), saveDrawingSettings: vi.fn(), cancelDrawingTask: vi.fn(),
  checkDrawingPreset: vi.fn(), fetchDrawingTask: vi.fn(), fetchDrawingTaskImage: vi.fn(),
  saveDrawingPromptModel: vi.fn(), activateDrawingPromptModel: vi.fn(), deleteDrawingPromptModel: vi.fn(),
  testDrawingPromptModel: vi.fn(), deleteDrawingTasks: vi.fn(), previewDrawingPreset: vi.fn(),
  releaseDrawingResources: vi.fn(), retryDrawingSend: vi.fn(), saveDrawingGroup: vi.fn(),
  fetchDrawingLoras: vi.fn(), fetchDrawingPreset: vi.fn(), fetchDrawingOnlinePreset: vi.fn(),
  saveDrawingPreset: vi.fn(), saveDrawingOnlinePreset: vi.fn(),
}))
vi.mock('@product/shared/api/bot-drawing', () => api)
enableAutoUnmount(afterEach)

it('accepts a 16 MiB preview and rejects a larger file before submission', async () => {
  api.fetchDrawingSettings.mockResolvedValue({ service_id: 'service', enabled: true, keep_drawing_warm: false,
    default_text_preset_id: null, default_edit_preset_id: 'edit', default_online_preset_id: null,
    row_version: 1, applied_version: 1, resource_configured: true, allow_private: false,
    event_ws_url: '', comfy_base_url: 'http://localhost:8188', groups: [] })
  api.fetchDrawingPresets.mockResolvedValue([{ id: 'edit', number: 10, name: '编辑', kind: 'image_edit',
    engine: 'comfy', enabled: true, revision: 1, row_version: 1, validation_state: 'ready', lora_keys: [] }])
  api.fetchDrawingGroups.mockResolvedValue([])
  api.fetchDrawingResources.mockResolvedValue({ state: 'available' })
  api.fetchDrawingTasks.mockResolvedValue({ items: [], next_after_id: null })
  api.fetchDrawingPromptModels.mockResolvedValue({ items: [], active_id: null, selection_version: 0 })
  api.previewDrawingPreset.mockResolvedValue({ task_id: 'fixture' })
  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false }, global: { stubs: {
    ElDrawer: { props: ['modelValue'], template: '<aside v-if="modelValue"><slot /></aside>' },
    ElButton: { template: '<button><slot /></button>' },
  } } })
  await flushPromises()
  async function openPreview(size: number) {
    await wrapper.get('[data-drawing-tab="workflows"]').trigger('click')
    await wrapper.findAll('button').find(button => button.text() === '试运行')!.trigger('click')
    const preview = wrapper.get('.drawing-preview')
    await preview.get('textarea').setValue('test')
    const input = preview.get<HTMLInputElement>('input[type="file"]')
    const file = new File(['x'], 'sample.png', { type: 'image/png' })
    Object.defineProperty(file, 'size', { value: size })
    Object.defineProperty(input.element, 'files', { configurable: true, value: [file] })
    await input.trigger('change')
    await preview.findAll('button').find(button => button.text() === '提交试运行')!.trigger('click')
    await flushPromises()
  }
  await openPreview(16 * 1024 * 1024)
  expect(api.previewDrawingPreset).toHaveBeenCalledTimes(1)
  await openPreview(16 * 1024 * 1024 + 1)
  expect(wrapper.get('.drawing-preview [role="alert"]').text()).toContain('16 MiB')
  expect(api.previewDrawingPreset).toHaveBeenCalledTimes(1)
})
