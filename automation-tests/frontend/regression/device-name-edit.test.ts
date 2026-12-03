import { enableAutoUnmount, mount } from '@vue/test-utils'
import { ElDialog, ElInput } from 'element-plus'
import { afterEach, expect, it } from 'vitest'
import type { TargetDevice, Terminal } from '@product/shared/api/terminals'
import LogicalPhoneNameEditor from '@product/modules/terminals/LogicalPhoneNameEditor.vue'
import TerminalNameEditor from '@product/modules/terminals/TerminalNameEditor.vue'

enableAutoUnmount(afterEach)

const terminal: Terminal = {
  terminal_id: 'terminal', installation_id: 'installation', terminal_type: 'android', display_name: 'S21 APK',
  service_status: 'online', acceptance_status: 'accepting', agent_version: '0.2.0', current_capability_profile_id: null,
  row_version: 1, name_version: 1, created_at: '2026-12-01T00:00:00Z', last_seen_at: null,
  delete: { allowed: false, refusal_code: null, refusal_message: null },
}
const phone: TargetDevice = {
  device_id: 'phone', display_name: '三星手机01', platform: 'android', mode: 'standalone',
  managing_terminal_id: 'terminal', row_version: 1, created_at: terminal.created_at, updated_at: terminal.created_at,
}

it('uses one icon button for terminal and logical phone names and opens the corresponding editor', async () => {
  const android = mount(TerminalNameEditor, { props: { terminal }, attachTo: document.body })
  const linux = mount(TerminalNameEditor, {
    props: { terminal: { ...terminal, terminal_type: 'linux', display_name: 'RK3576' } }, attachTo: document.body,
  })
  const logical = mount(LogicalPhoneNameEditor, { props: { device: phone }, attachTo: document.body })
  const iconPath = android.get('.device-name-edit svg path').attributes('d')

  for (const [wrapper, label, expectedName] of [
    [android, '修改终端名称', 'S21 APK'],
    [linux, '修改终端名称', 'RK3576'],
    [logical, '修改手机名称', '三星手机01'],
  ] as const) {
    const trigger = wrapper.get('button.device-name-edit')
    expect(trigger.attributes('aria-label')).toBe(label)
    expect(trigger.attributes('aria-haspopup')).toBe('dialog')
    expect(trigger.get('svg path').attributes('d')).toBe(iconPath)
    await trigger.trigger('click')
    expect(wrapper.getComponent(ElDialog).props('modelValue')).toBe(true)
    expect(wrapper.getComponent(ElInput).props('modelValue')).toBe(expectedName)
  }
})
