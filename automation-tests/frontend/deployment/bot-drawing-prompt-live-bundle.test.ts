import fs from 'node:fs'
import path from 'node:path'
import * as Vue from 'vue'
import { mount } from '@vue/test-utils'
import { expect, it } from 'vitest'

const root = path.resolve('../artifacts/drawing-prompt-detail')
const baselinePath = path.join(root, 'frontend-live/assets/BotManagement-drawing-diagnostics-20261111.js')
const candidatePath = path.join(root, 'frontend-candidate/assets/BotManagement-drawing-prompt-detail-20261112.js')
const available = [baselinePath, candidatePath].every(file => fs.existsSync(file))

function replacement() {
  const baseline = fs.readFileSync(baselinePath, 'utf8')
  const candidate = fs.readFileSync(candidatePath, 'utf8')
  const manifest = JSON.parse(fs.readFileSync(path.join(root, 'frontend-candidate/manifest.json'), 'utf8'))
  const prefix = baseline.slice(0, manifest.start)
  const suffix = baseline.slice(manifest.end)
  expect(candidate.startsWith(prefix)).toBe(true)
  expect(candidate.endsWith(suffix)).toBe(true)
  return candidate.slice(prefix.length, candidate.length - suffix.length)
}

it.skipIf(!available)('replaces only the live task prompt sections and preserves the surrounding application', () => {
  const fragment = replacement()
  expect(fragment).toContain('原始输入')
  expect(fragment).toContain('许愿模型整理结果')
  expect(fragment).toContain('实际生图提示词')
})

it.skipIf(!available)('renders the actual live replacement with distinct prompt sources', () => {
  const code = replacement()
  const render = (value: object) => new Function('_createElementVNode', '_createTextVNode', '_createVNode', '_Fragment', 'taskDetail',
    `return ${code}`)(Vue.createElementVNode, Vue.createTextVNode, Vue.createVNode, Vue.Fragment, Vue.ref(value))
  const details = { operation: 'draw', generation_status: 'succeeded',
    prompt_input: { text: '画一个女孩', negative: '' }, prompt_input_source: 'recorded',
    model_prompt_state: 'ready', model_prompt_source: 'recorded',
    model_prompt: { positive: '1girl', negative: 'blur' }, submitted_prompt_source: 'recorded',
    submitted_prompt: { engine: 'comfy', stages: [
      { positive: '换背景', negative: 'lowres' }, { positive: '1girl, nsfw', negative: 'blur' },
    ] } }
  const page = mount(Vue.defineComponent({ setup: () => () => Vue.h('div', { class: 'drawing-task-detail' }, [render(details)]) }))
  const sections = page.findAll('section')
  expect(sections.map(section => section.get('h4').text())).toEqual(['原始输入', '许愿模型整理结果', '实际生图提示词'])
  expect(sections[0]!.text()).toContain('画一个女孩')
  expect(sections[1]!.text()).toContain('1girl')
  expect(sections[2]!.text()).toContain('第二阶段')
  expect(sections[2]!.text()).toContain('1girl, nsfw')
  page.unmount()
})

it.skipIf(!available)('does not claim a model result or delivery for missing and unknown data', () => {
  const code = replacement()
  const render = (value: object) => new Function('_createElementVNode', '_createTextVNode', '_createVNode', '_Fragment', 'taskDetail',
    `return ${code}`)(Vue.createElementVNode, Vue.createTextVNode, Vue.createVNode, Vue.Fragment, Vue.ref(value))
  const page = mount(Vue.defineComponent({ setup: () => () => Vue.h('div', [render({ operation: 'draw',
    prompt_input: { text: '测试', negative: '' }, model_prompt_state: 'skipped',
    submitted_prompt_source: 'recorded', online_request_sent: false,
    submitted_prompt: { engine: 'openai', text: 'test prompt' } })]) }))
  expect(page.text()).toContain('未使用许愿提示词模型')
  expect(page.text()).toContain('请求是否送达尚未确认')
  page.unmount()
})
