import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { compileStyle, parse } from 'vue/compiler-sfc'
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
afterEach(() => document.head.querySelector('[data-drawing-layout-test]')?.remove())

it('keeps workflow scope radios compact while preserving the text field styling and selection', async () => {
  const path = resolve(process.cwd(), 'src/modules/bots/drawing/AiDrawingSettings.vue')
  const { descriptor } = parse(readFileSync(path, 'utf8'))
  const scopeId = (AiDrawingSettings as { __scopeId: string }).__scopeId
  const css = compileStyle({ source: descriptor.styles[0]!.content, filename: path, id: scopeId, scoped: true })
  expect(css.errors).toEqual([])
  const style = document.createElement('style')
  style.dataset.drawingLayoutTest = ''
  style.textContent = css.code
  document.head.append(style)

  api.fetchDrawingSettings.mockResolvedValue({ service_id: 'service', enabled: true, keep_drawing_warm: false,
    default_text_preset_id: null, default_edit_preset_id: null, default_online_preset_id: null,
    row_version: 1, applied_version: 1, resource_configured: true, allow_private: false,
    event_ws_url: '', comfy_base_url: 'http://localhost:8188', groups: ['123'] })
  api.fetchDrawingPresets.mockResolvedValue([{ id: 'preset', number: 1, name: '文生图', kind: 'txt2img',
    engine: 'comfy', enabled: true, revision: 1, row_version: 1, validation_state: 'ready', lora_keys: [] }])
  api.fetchDrawingGroups.mockResolvedValue([{ group_id: '123', mode: 'green', restrict_workflows: false,
    allowed_preset_ids: [], row_version: 1 }])
  api.fetchDrawingResources.mockResolvedValue({ state: 'available' })
  api.fetchDrawingTasks.mockResolvedValue({ items: [], next_after_id: null })
  api.fetchDrawingPromptModels.mockResolvedValue({ items: [], active_id: null, selection_version: 0 })

  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false }, attachTo: document.body })
  await flushPromises()
  await wrapper.get('[data-drawing-tab="groups"]').trigger('click')
  const radios = wrapper.findAll('.drawing-group-options > label > input[type="radio"]')
  expect(radios).toHaveLength(2)
  for (const radio of radios) expect(getComputedStyle(radio.element).width).not.toBe('100%')
  expect(getComputedStyle(wrapper.get('[data-drawing-field="event-url"]').element).width).not.toBe('')

  await wrapper.get('[data-drawing-scope="restricted"]').setValue()
  expect(wrapper.get('[data-drawing-allowed="preset"]').exists()).toBe(true)
  await wrapper.get('[data-drawing-scope="all"]').setValue()
  expect(wrapper.find('[data-drawing-allowed="preset"]').exists()).toBe(false)
})
