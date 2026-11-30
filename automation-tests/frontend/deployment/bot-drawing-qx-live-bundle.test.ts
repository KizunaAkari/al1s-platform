import fs from 'node:fs'
import path from 'node:path'
import ts from 'typescript'
import * as Vue from 'vue'
import { flushPromises, mount } from '@vue/test-utils'
import { expect, it, vi } from 'vitest'

const oldFile=path.resolve('../artifacts/qq-drawing-lora-20261110/frontend/assets/BotManagement-drawing-lora-20261110.js')
const newFile=path.resolve('../artifacts/qq-drawing-preset-import-20261110/frontend/assets/BotManagement-drawing-qx-20261110b.js')
const available=[oldFile,newFile].every(file=>fs.existsSync(file))
const before=available?fs.readFileSync(oldFile,'utf8'):''
const after=available?fs.readFileSync(newFile,'utf8'):''

function spans(source:string) {
  const tree=ts.createSourceFile('bundle.js',source,ts.ScriptTarget.Latest,true)
  let editor:[number,number]|undefined,errorMap:[number,number]|undefined
  function visit(node:ts.Node) {
    if(ts.isVariableDeclaration(node)&&node.name.getText(tree)==='Cf'&&node.initializer)
      editor=[node.initializer.getStart(tree),node.initializer.end]
    if(ts.isPropertyAssignment(node)&&node.name.getText(tree).replaceAll(/['"]/g,'')==='drawing_negative_unsupported'
      &&ts.isObjectLiteralExpression(node.parent))errorMap=[node.parent.getStart(tree),node.parent.end]
    ts.forEachChild(node,visit)
  }
  visit(tree)
  if(!editor||!errorMap)throw new Error('live editor or error map missing')
  return {editor,errorMap}
}

it.skipIf(!available)('preserves the live bundle outside the editor and error messages',()=>{
  const mask=(source:string)=>{
    const s=spans(source),list=[s.editor,s.errorMap].sort((a,b)=>b[0]-a[0])
    for(const [start,end] of list)source=source.slice(0,start)+'__changed__'+source.slice(end)
    return source
  }
  expect(mask(after)).toBe(mask(before))
  const tree=ts.createSourceFile('bundle.js',after,ts.ScriptTarget.Latest,true),edits:[number,number,string][]=[]
  for(const node of tree.statements){
    if(ts.isImportDeclaration(node)){
      const names:string[]=[];if(node.importClause?.name)names.push(node.importClause.name.text)
      const imports=node.importClause?.namedBindings
      if(imports&&ts.isNamedImports(imports))names.push(...imports.elements.map(item=>item.name.text))
      if(imports&&ts.isNamespaceImport(imports))names.push(imports.name.text)
      edits.push([node.getStart(tree),node.end,names.map(name=>`const ${name}=stub;`).join('')])
    }else if(ts.isExportDeclaration(node)||ts.isExportAssignment(node))edits.push([node.getStart(tree),node.end,''])
  }
  let executable=after
  for(const [start,end,value] of edits.sort((a,b)=>b[0]-a[0]))executable=executable.slice(0,start)+value+executable.slice(end)
  const stub:unknown=new Proxy(()=>stub,{get:()=>stub,apply:()=>stub})
  expect(()=>new Function('stub',executable)(stub)).not.toThrow()
})

it.skipIf(!available)('renders stage bindings in the patched live editor without losing LoRA controls',async()=>{
  const graph={
    '1':{class_type:'TextEncodeQwenImage21',inputs:{prompt:'',negative_prompt:''}},
    '2':{class_type:'ImageReceiver',inputs:{image_data:''}},
    '3':{class_type:'KSampler',inputs:{seed:1}},
    '4':{class_type:'CLIPTextEncode',inputs:{text:''}},
    '5':{class_type:'CLIPTextEncode',inputs:{text:''}},
    '6':{class_type:'KSampler',inputs:{seed:2}},
    '7':{class_type:'SaveImage',inputs:{filename_prefix:'test'}},
    '8':{class_type:'LoraLoader',inputs:{lora_name:'style.safetensors',strength_model:0.7,strength_clip:0.7}},
  }
  const fetch=vi.fn().mockResolvedValue({name:'串联',kind:'image_edit',enabled:true,graph,row_version:3,aliases:{},bindings:{
    positive:{node_id:'1',input_name:'prompt'},negative:{node_id:'1',input_name:'negative_prompt'},
    image:{node_id:'2',input_name:'image_data'},seed:{node_id:'3',input_name:'seed'},output:{node_id:'7'},
    positive_prefix:'',negative_prefix:'',secondary_positive:{node_id:'4',input_name:'text'},
    secondary_negative:{node_id:'5',input_name:'text'},secondary_seed:{node_id:'6',input_name:'seed'},
    secondary_positive_prefix:'',secondary_negative_prefix:''}})
  const save=vi.fn().mockResolvedValue({id:'preset',number:4,revision:2,row_version:4})
  const get=vi.fn().mockResolvedValue({data:{items:['style.safetensors']}})
  const bindings:Record<string,unknown>={xe:Vue.defineComponent,u:Vue.toDisplayString,e:Vue.createElementVNode,
    l:Vue.openBlock,s:Vue.createElementBlock,I:Vue.createCommentVNode,oe:Vue.vModelText,T:Vue.withDirectives,
    B:Vue.createTextVNode,Ce:Vue.vModelSelect,be:Vue.renderList,pe:Vue.Fragment,se:Vue.unref,ie:Vue.createVNode,
    le:Vue.computed,b:Vue.ref,ge:Vue.watch,Ve:Vue.defineComponent({render:()=>null}),tf:fetch,lf:save,ce:{get},
    Te:(id:string,suffix:string)=>`/bots/ai/drawing/${id}/${suffix}`}
  const [start,end]=spans(after).editor
  const component=new Function(...Object.keys(bindings),`return (${after.slice(start,end)})`)(...Object.values(bindings))
  const page=mount(component,{props:{serviceId:'qq',presetId:'preset',open:true}})
  await flushPromises()
  expect(page.text()).toContain('【编辑】')
  expect((page.get('[data-field="secondary-positive"]').element as HTMLSelectElement).value).toBe('4:text')
  expect((page.get('[data-lora-model-weight="8"]').element as HTMLInputElement).value).toBe('0.7')
  await page.get('[data-action="save-preset"]').trigger('click');await flushPromises()
  expect(save).toHaveBeenCalledWith('qq','preset',expect.objectContaining({bindings:expect.objectContaining({
    secondary_positive:{node_id:'4',input_name:'text'},secondary_negative:{node_id:'5',input_name:'text'},
  })}),3,expect.any(String))
  page.unmount()
})
