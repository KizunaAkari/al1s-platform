import fs from 'node:fs'
import path from 'node:path'
import ts from 'typescript'
import * as Vue from 'vue'
import { flushPromises, mount } from '@vue/test-utils'
import { expect, it, vi } from 'vitest'

const beforeFile = path.resolve('../artifacts/trading-source-reconcile-20261110/frontend/assets/BotManagement-trading-names-82d417e0.js')
const afterFile = path.resolve('../artifacts/qq-drawing-lora-20261110/frontend/assets/BotManagement-drawing-lora-20261110.js')
const available = [beforeFile, afterFile].every(file => fs.existsSync(file))
const before = available ? fs.readFileSync(beforeFile, 'utf8') : ''
const after = available ? fs.readFileSync(afterFile, 'utf8') : ''

function editorSpan(source: string): [number, number] {
  const tree = ts.createSourceFile('bundle.js', source, ts.ScriptTarget.Latest, true)
  let result: [number, number] | undefined
  function visit(node: ts.Node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(tree) === 'Cf' && node.initializer)
      result = [node.initializer.getStart(tree), node.initializer.end]
    ts.forEachChild(node, visit)
  }
  visit(tree)
  if (!result) throw new Error('drawing editor missing')
  return result
}

it.skipIf(!available)('changes only the existing drawing editor in the live bundle', () => {
  const mask = (source: string) => {
    const [start, end] = editorSpan(source)
    return source.slice(0, start) + '__editor__' + source.slice(end)
  }
  expect(mask(after)).toBe(mask(before))
  const tree = ts.createSourceFile('bundle.js', after, ts.ScriptTarget.Latest, true)
  const edits: [number, number, string][] = []
  for (const node of tree.statements) {
    if (ts.isImportDeclaration(node)) {
      const names: string[] = []
      if (node.importClause?.name) names.push(node.importClause.name.text)
      const imports = node.importClause?.namedBindings
      if (imports && ts.isNamedImports(imports)) names.push(...imports.elements.map(item => item.name.text))
      if (imports && ts.isNamespaceImport(imports)) names.push(imports.name.text)
      edits.push([node.getStart(tree), node.end, names.map(name => `const ${name}=stub;`).join('')])
    } else if (ts.isExportDeclaration(node) || ts.isExportAssignment(node)) edits.push([node.getStart(tree), node.end, ''])
  }
  let executable = after
  for (const [start, end, replacement] of edits.sort((a,b) => b[0] - a[0]))
    executable = executable.slice(0,start) + replacement + executable.slice(end)
  const stub: unknown = new Proxy(() => stub, { get: () => stub, apply: () => stub })
  expect(() => new Function('stub', executable)(stub)).not.toThrow()
})

it.skipIf(!available)('opens the live-based editor, reads LoRAs and saves changed weights', async () => {
  const workflow = {
    '1': { class_type: 'CheckpointLoaderSimple', inputs: { ckpt_name: 'sdxl.safetensors' } },
    '2': { class_type: 'CLIPTextEncode', inputs: { clip: ['4', 1], text: '' } },
    '3': { class_type: 'KSampler', inputs: { model: ['4', 0] } },
    '4': { class_type: 'LoraLoader', inputs: { model: ['1', 0], clip: ['1', 1],
      lora_name: 'character.safetensors', strength_model: 0.7, strength_clip: 0.7 } },
    '5': { class_type: 'SaveImage', inputs: { images: ['3', 0], filename_prefix: 'test' } },
  }
  const fetch = vi.fn().mockResolvedValue({name:'已有预设',kind:'txt2img',enabled:true,graph:workflow,row_version:3,aliases:{},
    bindings:{positive:{node_id:'2',input_name:'text'},negative:null,image:null,seed:null,output:{node_id:'5'},positive_prefix:'',negative_prefix:''}})
  const save = vi.fn().mockResolvedValue({id:'preset',number:1,revision:2,row_version:4})
  const get = vi.fn().mockResolvedValue({data:{items:['character.safetensors','style.safetensors']}})
  const bindings: Record<string, unknown> = {
    xe:Vue.defineComponent,u:Vue.toDisplayString,e:Vue.createElementVNode,l:Vue.openBlock,s:Vue.createElementBlock,
    I:Vue.createCommentVNode,oe:Vue.vModelText,T:Vue.withDirectives,B:Vue.createTextVNode,Ce:Vue.vModelSelect,
    be:Vue.renderList,pe:Vue.Fragment,se:Vue.unref,ie:Vue.createVNode,le:Vue.computed,b:Vue.ref,ge:Vue.watch,
    Ve:Vue.defineComponent({render:()=>null}),tf:fetch,lf:save,ce:{get},
    Te:(id:string,suffix:string)=>`/bots/ai/drawing/${id}/${suffix}`,
  }
  const [start,end] = editorSpan(after)
  const component = new Function(...Object.keys(bindings), `return (${after.slice(start,end)})`)(...Object.values(bindings))
  const page = mount(component,{props:{serviceId:'qq',presetId:'preset',open:true}})
  await flushPromises()
  expect(get).toHaveBeenCalledWith('/bots/ai/drawing/qq/loras')
  await page.get('[data-lora-model-weight="4"]').setValue('0.85')
  await page.get('[data-action="save-preset"]').trigger('click')
  await flushPromises()
  expect(save).toHaveBeenCalledWith('qq','preset',expect.objectContaining({graph:expect.objectContaining({
    '4':expect.objectContaining({inputs:expect.objectContaining({strength_model:0.85})}),
  })}),3,expect.any(String))
  page.unmount()
})
