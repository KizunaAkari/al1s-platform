import fs from 'node:fs'
import path from 'node:path'
import ts from 'typescript'
import * as Vue from 'vue'
import { flushPromises, mount } from '@vue/test-utils'
import { expect, it, vi } from 'vitest'

const oldFile = path.resolve('../artifacts/drawing-preview-live-baseline/assets/BotManagement-drawing-commands-20261111.js')
const newFile = path.resolve('../artifacts/drawing-preview-candidate/frontend/assets/BotManagement-drawing-preview-drawer-20261111.js')
const available = [oldFile, newFile].every(file => fs.existsSync(file))
const before = available ? fs.readFileSync(oldFile, 'utf8') : ''
const after = available ? fs.readFileSync(newFile, 'utf8') : ''

function spans(source: string) {
  const tree = ts.createSourceFile('bundle.js', source, ts.ScriptTarget.Latest, true)
  const found: Record<string, [number, number]> = {}
  function visit(node: ts.Node) {
    if (ts.isVariableDeclaration(node) && ts.isIdentifier(node.name) && ['Cf', 'wb'].includes(node.name.text) && node.initializer)
      found[node.name.text] = [node.initializer.getStart(tree), node.initializer.end]
    ts.forEachChild(node, visit)
  }
  visit(tree)
  if (!found.Cf || !found.wb) throw new Error('drawing components missing')
  return found as { Cf: [number, number]; wb: [number, number] }
}

it.skipIf(!available)('keeps the live bundle outside the drawing settings component unchanged', () => {
  const mask = (source: string) => {
    const values = [spans(source).wb]
    for (const [start, end] of values) source = source.slice(0, start) + '__drawing__' + source.slice(end)
    return source
  }
  expect(mask(after)).toBe(mask(before))
})

it.skipIf(!available)('keeps existing editors and opens the live preview in a side drawer', async () => {
  const stored = { id: 'edit', number: 4, name: '串联', kind: 'image_edit', enabled: true, row_version: 3,
    graph: { '1': { class_type: 'CLIPTextEncode', inputs: { text: '' } },
      '2': { class_type: 'ImageReceiver', inputs: { image_data: '' } },
      '3': { class_type: 'SaveImage', inputs: { filename_prefix: 'test' } } }, aliases: {},
    bindings: { positive: { node_id: '1', input_name: 'text' }, negative: null, image: { node_id: '2', input_name: 'image_data' },
      seed: null, output: { node_id: '3', output_index: 0 }, positive_prefix: '', negative_prefix: '' } }
  const fetchPreset = vi.fn().mockResolvedValue(stored)
  const savePreset = vi.fn().mockRejectedValue(new Error('drawing_preset_number_duplicate'))
  const localBindings: Record<string, unknown> = { xe: Vue.defineComponent, u: Vue.toDisplayString, e: Vue.createElementVNode,
    l: Vue.openBlock, s: Vue.createElementBlock, I: Vue.createCommentVNode, oe: Vue.vModelText, T: Vue.withDirectives,
    B: Vue.createTextVNode, Ce: Vue.vModelSelect, be: Vue.renderList, pe: Vue.Fragment, se: Vue.unref, ie: Vue.createVNode,
    le: Vue.computed, b: Vue.ref, ge: Vue.watch, Ve: Vue.defineComponent({ render: () => null }), tf: fetchPreset, lf: savePreset,
    ce: { get: vi.fn().mockResolvedValue({ data: { items: [] } }) }, Te: (_id: string, suffix: string) => suffix }
  const [localStart, localEnd] = spans(after).Cf
  const local = new Function(...Object.keys(localBindings), `return (${after.slice(localStart, localEnd)})`)(...Object.values(localBindings))
  const settings = { enabled: true, keep_drawing_warm: false, allow_private: false, event_ws_url: 'ws://bot:3001',
    comfy_base_url: 'http://host.docker.internal:8188', groups: [], default_text_preset_id: null,
    default_edit_preset_id: null, default_online_preset_id: null, row_version: 1, applied_version: 1 }
  const presets = [{ ...stored, revision: 1, validation_state: 'ready', engine: 'comfy', lora_keys: [] },
    { id: 'online', number: 6, name: '线上', kind: 'both', engine: 'openai', enabled: true,
      revision: 1, row_version: 2, validation_state: 'ready', lora_keys: [] }]
  const request = vi.fn().mockRejectedValue(new Error('drawing_preset_number_duplicate'))
  const get = vi.fn().mockImplementation(async (url: string) => {
    if (url.endsWith('/prompt-models')) return { data: { items: [], active_id: null, selection_version: 1 } }
    if (url.endsWith('/tasks')) return { data: { items: [], next_after_id: null } }
    if (url.endsWith('/presets/online')) return { data: { id: 'online', number: 6, name: '线上',
      model_id: 'gpt-image-2.6-flare', base_url: '', network_mode: 'direct', size: 'auto', quality: 'auto',
      use_prompt_model: false, enabled: true, row_version: 2, secret_configured: true } }
    return { data: {} }
  })
  const drawer = Vue.defineComponent({ props: ['modelValue', 'beforeClose'], setup(props, { slots }) {
    return () => props.modelValue ? Vue.h('aside', { role: 'dialog' }, slots.default?.()) : null
  } })
  const noop = Vue.defineComponent({ render: () => null })
  const bindings: Record<string, unknown> = { xe: Vue.defineComponent, be: Vue.renderList, pe: Vue.Fragment, l: Vue.openBlock,
    s: Vue.createElementBlock, u: Vue.toDisplayString, e: Vue.createElementVNode, se: Vue.unref, I: Vue.createCommentVNode,
    B: Vue.createTextVNode, Fe: Vue.vModelCheckbox, T: Vue.withDirectives, oe: Vue.vModelText, pt: Vue.withKeys,
    Ce: Vue.vModelSelect, we: Vue.normalizeClass, ft: Vue.withModifiers, _e: Vue.vShow, ke: Vue.createBlock,
    qe: Vue.withCtx, ie: Vue.createVNode, tt: Vue.createStaticVNode, le: Vue.computed, Be: Vue.onBeforeUnmount,
    Re: Vue.onMounted, b: Vue.ref, ge: Vue.watch, Se: noop, drawingCheckbox: noop, drawingDialog: noop, vl: drawer,
    dl: {}, drawingPopover: noop, Ke: noop, Me: () => {}, Uf: local, rf: vi.fn(), af: vi.fn(),
    Yp: vi.fn().mockResolvedValue([]), ct: vi.fn().mockResolvedValue(presets),
    ht: vi.fn().mockResolvedValue({ state: 'available', media_used_bytes: 0, media_limit_bytes: 1024 }),
    vt: vi.fn().mockResolvedValue(settings), of: vi.fn(), nf: vi.fn(), sf: vi.fn(), uf: vi.fn(), ef: vi.fn(), Zp: vi.fn(),
    ce: { get, request, post: vi.fn(), put: vi.fn(), delete: vi.fn() },
    Te: (id: string, suffix: string) => `/bots/ai/drawing/${id}/${suffix}`,
    lt: (version: number, key: string) => ({ 'If-Match': String(version), 'Idempotency-Key': key }) }
  const [parentStart, parentEnd] = spans(after).wb
  const component = new Function(...Object.keys(bindings), `return (${after.slice(parentStart, parentEnd)})`)(...Object.values(bindings))
  const page = mount(component, { props: { serviceId: 'qq', active: true } })
  await flushPromises()
  await page.get('[data-drawing-tab="workflows"]').trigger('click')
  expect(page.text()).toContain('/p2p4')
  await page.findAll('button').find(button => button.text() === '编辑')!.trigger('click')
  await flushPromises()
  expect(page.get('aside[role="dialog"]').find('[data-field="preset-number"]').exists()).toBe(true)
  await page.get('[data-field="preset-number"]').setValue('7')
  await page.get('[data-action="save-preset"]').trigger('click')
  await flushPromises()
  expect(page.text()).toContain('保存失败：该编号已被其他工作流使用。')
  const confirm = vi.spyOn(window, 'confirm').mockReturnValue(true)
  await page.findAll('button').find(button => button.text() === '关闭')!.trigger('click')
  await page.findAll('button').filter(button => button.text() === '编辑')[1]!.trigger('click')
  await flushPromises()
  expect((page.get('[data-online-field="number"]').element as HTMLInputElement).value).toBe('6')
  await page.get('[data-online-field="number"]').setValue('4')
  await page.get('aside form').trigger('submit')
  await flushPromises()
  expect(request).toHaveBeenCalledWith(expect.objectContaining({ data: expect.objectContaining({ number: 4 }) }))
  expect(page.text()).toContain('保存失败：该编号已被其他工作流使用。')
  await page.findAll('button').find(button => button.text() === '×')!.trigger('click')
  await page.findAll('button').find(button => button.text() === '试运行（计费）')!.trigger('click')
  const preview = page.get('aside[role="dialog"]')
  expect(preview.find('.drawing-preview textarea').exists()).toBe(true)
  expect(preview.text()).toContain('线上试运行会产生费用')
  expect(page.find('#drawing-panel-workflows > .drawing-preview').exists()).toBe(false)
  confirm.mockRestore()
  page.unmount()
})
