import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { ElMessageBox } from 'element-plus'
import AiDrawingSettings from '@product/modules/bots/drawing/AiDrawingSettings.vue'
import AiDrawingOnlinePresetEditor from '@product/modules/bots/drawing/AiDrawingOnlinePresetEditor.vue'
import AiDrawingPresetEditor from '@product/modules/bots/drawing/AiDrawingPresetEditor.vue'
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
    { id: 'online', number: 1, name: '线上预设', kind: 'both', engine: 'openai', enabled: true,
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

it.each([0, 1, 2])('cleans only selected drawing history in bounded batches (uncertain batch: %s)', async failingBatch => {
  const rows = Array.from({ length: 54 }, (_, i) => ({ id: 'row-' + (i + 1), origin: 'qq', operation: 'draw',
    generation_status: 'succeeded', cleanup_status: 'done', send_status: 'sent', deletion_state: 'visible' }))
  api.fetchDrawingTasks.mockImplementation(async (_id, view) => ({ items: view === 'history' ? rows : [] }))
  const confirm = vi.spyOn(ElMessageBox, 'confirm').mockResolvedValue('confirm')
  let batch = 0
  api.deleteDrawingTasks.mockImplementation(async (_id, ids) => {
    if (++batch === failingBatch) throw new Error('unknown')
    return { deleted: ids, pending: [] }
  })
  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false },
    global: { stubs: { ElPopover: { template: '<span><slot name="reference" /></span>' },
      ElDialog: { props: ['modelValue'], template: '<aside v-if="modelValue"><slot /><slot name="footer" /></aside>' } } } })
  await flushPromises()
  await wrapper.get('[data-drawing-tab="tasks"]').trigger('click')
  await wrapper.get('.drawing-cleanup-trigger').trigger('click')
  const dialog = wrapper.get('aside')
  const button = (name: string) => dialog.findAll('button').find(item => item.text().includes(name))!
  await button('全选已加载').trigger('click')
  expect(button('删除选中').text()).toContain('54')
  await button('清空选择').trigger('click')
  await dialog.get('input[placeholder]').setValue('3-10、15')
  await button('仅选范围').trigger('click')
  expect(button('删除选中').text()).toContain('9')
  await dialog.get('input[placeholder]').setValue('0-99')
  await button('仅选范围').trigger('click')
  expect(dialog.get('[role="alert"]').text()).toContain('序号')
  expect(button('删除选中').text()).toContain('9')
  await button('全选已加载').trigger('click')
  await dialog.findAll('input[type="checkbox"]')[1]!.setValue(false)
  expect(api.deleteDrawingTasks).not.toHaveBeenCalled()
  await button('删除选中').trigger('click')
  await flushPromises()
  expect(confirm).toHaveBeenCalledOnce()
  const ids = rows.filter(r => r.id !== 'row-2').map(r => r.id)
  expect(api.deleteDrawingTasks.mock.calls.map(call => call[1])).toEqual(failingBatch === 1 ? [ids.slice(0, 50)] : [ids.slice(0, 50), ids.slice(50)])
  if (failingBatch) {
    expect(dialog.get('[role="alert"]').text()).toContain('后续批次未提交')
    expect(button('删除选中').text()).toContain(failingBatch === 1 ? '53' : '3')
  } else {
    expect(api.deleteDrawingTasks.mock.calls[0]![2]).not.toBe(api.deleteDrawingTasks.mock.calls[1]![2])
  }
})

it('pairs each stage with its own prompt and keeps unavailable results separate', async () => {
  const task = { id: 'drawing-1', operation: 'draw', origin: 'admin_preview', generation_status: 'succeeded',
    capture_intermediate: true, has_image: true, has_intermediate_image: false, prompt_status: 'ready',
    submitted_prompt_source: 'reconstructed', submitted_prompt: { engine: 'comfy', stages: [
      { positive: 'edit input', negative: '' }, { positive: 'final input', negative: 'refine negative' }] },
    stage_prompts: { edit: { input: 'edit input', model: null, positive: 'edit input', negative: '' },
      refine: { input: 'refine wish', model: 'fixture model', positive: 'generated tags', negative: '' } },
    prompt_input: { text: 'original wish', negative: '' } }
  api.fetchDrawingTasks.mockImplementation(async (_id, view) => ({ items: view === 'history' ? [task] : [] }))
  api.fetchDrawingTask.mockResolvedValue(task)
  api.fetchDrawingTaskImage.mockRejectedValue(new Error('fixture'))
  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false },
    global: { stubs: { ElDrawer: { props: ['modelValue'], template: '<aside v-if="modelValue"><slot /></aside>' } } } })
  await flushPromises()
  await wrapper.get('[data-drawing-tab="tasks"]').trigger('click')
  await wrapper.get('.drawing-history-row .drawing-actions button').trigger('click')
  await flushPromises()
  const [edit, refine] = wrapper.findAll('.drawing-result-card')
  expect(edit!.text()).toContain('edit input')
  expect(edit!.text()).toContain('暂无可查看的图片')
  expect(edit!.text()).not.toContain('final input')
  expect(refine!.text()).toContain('final input')
  expect(refine!.get('[role="alert"]').text()).toContain('图片暂不可查看')
  expect(refine!.get('details').text()).toContain('generated tags')
  expect(wrapper.get('.drawing-task-detail').text()).toContain('根据任务保存的工作流版本还原')
  expect(api.fetchDrawingTaskImage.mock.calls).toEqual([['service', 'drawing-1', 'final']])
})

it('shows the current image edit preset under the pp command', async () => {
  api.fetchDrawingPresets.mockResolvedValueOnce([
    { id: 'edit', number: 10, name: 'Qwen', kind: 'image_edit', engine: 'comfy', enabled: true,
      revision: 1, row_version: 1, validation_state: 'ready', lora_keys: [] },
  ])
  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false } })
  await flushPromises()
  expect(wrapper.get('[data-drawing-field="default-edit"]').text()).toContain('/pp10 Qwen')
  expect(wrapper.get('section[aria-label="本地 ComfyUI"]').text()).toContain('/pp10')
})

it('edits only the sampler fed by the re-encoded image and saves its denoise as the preset default', async () => {
  const graph = {
    refine: { class_type: 'KSampler', inputs: { latent_image: ['encoded', 0], denoise: 0.15 } },
    first: { class_type: 'KSampler', inputs: { latent_image: ['edit', 2], denoise: 1 } },
    edit: { class_type: 'TextEncodeQwenImage21', inputs: { prompt: '', negative_prompt: '' } },
    encoded: { class_type: 'VAEEncode', inputs: {} },
    load: { class_type: 'LoadImage', inputs: { image: 'fixture.png' } },
    pos: { class_type: 'CLIPTextEncode', inputs: { text: '' } },
    neg: { class_type: 'CLIPTextEncode', inputs: { text: '' } },
    save: { class_type: 'SaveImage', inputs: {} },
  }
  const binding = (node_id: string, input_name: string) => ({ node_id, input_name })
  api.fetchDrawingPreset.mockResolvedValueOnce({ name: '串联', number: 11, kind: 'image_edit', enabled: true,
    row_version: 2, aliases: {}, graph, bindings: { positive: binding('edit', 'prompt'), negative: binding('edit', 'negative_prompt'),
      image: binding('load', 'image'), output: { node_id: 'save' }, positive_prefix: '', negative_prefix: '',
      secondary_positive: binding('pos', 'text'), secondary_negative: binding('neg', 'text') } })
  api.fetchDrawingLoras.mockResolvedValueOnce({ items: [], trigger_words: {} })
  const wrapper = mount(AiDrawingPresetEditor, { props: { serviceId: 'service', presetId: 'chain', open: true,
    promptModels: [{ id: 'provider', name: 'Terra', model_id: 'fixture', row_version: 1, revision: 1,
      adapter_kind: 'openai_compatible', base_url: '', network_mode: 'direct', secret_configured: true }] } })
  await flushPromises()
  const edit = wrapper.get<HTMLSelectElement>('[data-field="prompt-route-edit"]')
  const refine = wrapper.get<HTMLSelectElement>('[data-field="prompt-route-refine"]')
  expect([edit.element.value, refine.element.value]).toEqual(['direct', 'direct'])
  await edit.setValue('provider')
  await refine.setValue('active')
  const denoise = wrapper.get<HTMLInputElement>('[data-field="refinement-denoise"]')
  expect(denoise.element.type).toBe('number')
  expect(denoise.element.value).toBe('0.15')
  const json = wrapper.get<HTMLTextAreaElement>('[data-field="workflow-json"]')
  const modified = JSON.parse(json.element.value)
  modified.refine.inputs.denoise = 0.35
  await json.setValue(JSON.stringify(modified))
  expect(denoise.element.value).toBe('0.35')
  const save = wrapper.get<HTMLButtonElement>('[data-action="save-preset"]')
  for (const value of ['', '-0.1', '1.2', '0.256']) {
    await denoise.setValue(value)
    expect(denoise.attributes('aria-invalid')).toBe('true')
    expect(save.element.disabled).toBe(true)
    expect(JSON.parse(json.element.value)).toEqual(modified)
  }
  for (const value of ['0', '1', '0.25']) {
    await denoise.setValue(value)
    expect(save.element.disabled).toBe(false)
    modified.refine.inputs.denoise = Number(value)
    expect(JSON.parse(json.element.value)).toEqual(modified)
  }
  expect(api.saveDrawingPreset).not.toHaveBeenCalled()
  await wrapper.get('[data-action="save-preset"]').trigger('click')
  await flushPromises()
  expect(api.saveDrawingPreset).toHaveBeenCalledWith('service', 'chain',
    expect.objectContaining({ graph: modified, prompt_routes: { edit: 'provider', refine: 'active' } }), 2, expect.any(String))
  delete modified.refine
  await json.setValue(JSON.stringify(modified))
  expect(wrapper.find('[data-field="refinement-denoise"]').exists()).toBe(false)
})

it('accepts an explicit number when creating a preset in either engine', async () => {
  const props = { serviceId: 'service', presetId: null, open: true }
  const local = mount(AiDrawingPresetEditor, { props })
  await local.get('[data-field="preset-number"]').setValue('7')
  const online = mount(AiDrawingOnlinePresetEditor, { props })
  await online.get('[data-online-field="name"]').setValue('精细出图')
  await online.get('form').trigger('submit')
  expect(online.get('[role="alert"]').text()).toContain('编号')
  await online.get('[data-online-field="number"]').setValue('7')
  await online.get('form').trigger('submit')
  expect(api.saveDrawingOnlinePreset).toHaveBeenCalledWith('service', null, expect.objectContaining({
    name: '精细出图', number: 7,
  }), 0, expect.any(String))
})

it.each([true, false])('round-trips an optional second-stage LoRA (fixed style: %s)', async withStyle => {
  const base = withStyle ? 'style' : 'ckpt'
  const graph = {
    ckpt: { class_type: 'CheckpointLoaderSimple', inputs: { ckpt_name: 'fixture' } },
    ...(withStyle ? { style: { class_type: 'LoraLoader', inputs: { model: ['ckpt', 0], clip: ['ckpt', 1],
      lora_name: 'style.safetensors', strength_model: 0.25, strength_clip: 0.25 } } } : {}),
    skip: { class_type: 'CLIPSetLastLayer', inputs: { clip: [base, 1], stop_at_clip_layer: -2 } },
    first: { class_type: 'KSampler', inputs: { latent_image: ['edit', 2], denoise: 1 } },
    edit: { class_type: 'TextEncodeQwenImage21', inputs: { prompt: '', negative_prompt: '' } },
    refine: { class_type: 'KSampler', inputs: { model: [base, 0], positive: ['pos', 0], negative: ['neg', 0], latent_image: ['encoded', 0], denoise: 0.3 } },
    pos: { class_type: 'CLIPTextEncode', inputs: { text: '', clip: ['skip', 0] } },
    neg: { class_type: 'CLIPTextEncode', inputs: { text: '', clip: ['skip', 0] } },
    encoded: { class_type: 'VAEEncode', inputs: { vae: ['ckpt', 2] } },
    load: { class_type: 'LoadImage', inputs: { image: 'test.png' } }, save: { class_type: 'SaveImage', inputs: {} },
  }
  const port = (node_id: string, input_name: string) => ({ node_id, input_name })
  const preset = { name: 'chain', number: 11, row_version: 2, enabled: true, kind: 'image_edit', graph,
    aliases: withStyle ? { style: 'style.safetensors' } : {}, bindings: { positive: port('edit', 'prompt'),
      negative: port('edit', 'negative_prompt'), image: port('load', 'image'), output: { node_id: 'save' },
      positive_prefix: '', negative_prefix: '', secondary_positive: port('pos', 'text'), secondary_negative: port('neg', 'text') } }
  api.fetchDrawingPreset.mockResolvedValueOnce(preset)
  api.fetchDrawingLoras.mockResolvedValue({items: ['style.safetensors', 'a.safetensors', 'b.safetensors'],
    trigger_words: { 'a.safetensors': {words: 'scarf', version: 1}, 'b.safetensors': {words: 'ribbon', version: 2} }})
  const props = { serviceId: 'service', presetId: 'chain', open: true }
  const wrapper = mount(AiDrawingPresetEditor, { props })
  await flushPromises()
  const select = wrapper.get<HTMLSelectElement>('[data-field="refinement-lora"]')
  expect(select.element.value).toBe('')
  await select.setValue('a.safetensors')
  const input = wrapper.get<HTMLInputElement>('[data-field="refinement-lora-triggers"]')
  expect(input.element.value).toBe('scarf')
  await input.setValue('blue scarf')
  await select.setValue('b.safetensors')
  expect(input.element.value).toBe('ribbon')
  await input.setValue('')
  await select.setValue('a.safetensors')
  expect(input.element.value).toBe('blue scarf')
  await select.setValue('b.safetensors')
  await wrapper.get('[data-action="save-preset"]').trigger('click')
  await flushPromises()
  const draft = api.saveDrawingPreset.mock.calls[0]![2]
  expect(draft.lora_trigger_edits).toEqual([{file:'a.safetensors',words:'blue scarf',expected_version:1},
    {file:'b.safetensors',words:'',expected_version:2}])
  const id = draft.graph.refine.inputs.model[0]
  expect(draft.graph).toEqual({ ...graph,
    [id]: { class_type: 'LoraLoader', inputs: { model: [base, 0], clip: ['skip', 0], lora_name: 'b.safetensors',
      strength_model: 0.7, strength_clip: 0.7 } },
    refine: { ...graph.refine, inputs: { ...graph.refine.inputs, model: [id, 0] } },
    pos: { ...graph.pos, inputs: { ...graph.pos.inputs, clip: [id, 1] } },
    neg: { ...graph.neg, inputs: { ...graph.neg.inputs, clip: [id, 1] } },
  })
  api.fetchDrawingPreset.mockResolvedValueOnce({ ...preset, graph: draft.graph, aliases: { ...preset.aliases, temp: 'b.safetensors' } })
  api.fetchDrawingLoras.mockResolvedValueOnce({ items: [], trigger_words: {} })
  const reopened = mount(AiDrawingPresetEditor, { props })
  await flushPromises()
  const saved = reopened.get<HTMLSelectElement>('[data-field="refinement-lora"]')
  expect(saved.element.value).toBe('b.safetensors')
  await saved.setValue('')
  await reopened.get('[data-action="save-preset"]').trigger('click')
  await flushPromises()
  expect(api.saveDrawingPreset.mock.calls[1]![2]).toMatchObject({ graph, aliases: preset.aliases })
  expect(api.saveDrawingPreset.mock.calls[1]![2].graph).toEqual(graph)
  expect(api.saveDrawingPreset.mock.calls[1]![2].aliases).toEqual(preset.aliases)
})

it('confirms deletion and retains unrelated unsaved settings and group choices', async () => {
  const confirm = vi.spyOn(window, 'confirm').mockReturnValue(false)
  const wrapper = mount(AiDrawingSettings, { props: { serviceId: 'service', active: false } })
  await flushPromises()
  await wrapper.get('[data-drawing-field="event-url"]').setValue('ws://edited')
  await wrapper.get('[data-drawing-tab="workflows"]').trigger('click')
  const local = wrapper.get('section[aria-label="本地 ComfyUI"]')
  const online = wrapper.get('section[aria-label="线上 API"]')
  expect(local.findAll('article strong').map(el => el.text())).toEqual(['本地预设'])
  expect(online.findAll('article strong').map(el => el.text())).toEqual(['线上预设'])
  expect(local.text()).toContain('/wf1')
  expect(online.text()).toContain('/gpt1')
  expect(wrapper.get('[data-drawing-field="default-online"]').text()).toContain('/gpt1')
  expect(local.text()).toContain('导入工作流')
  expect(online.text()).toContain('试运行（计费）')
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
