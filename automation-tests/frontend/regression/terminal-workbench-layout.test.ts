import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { createMemoryHistory, createRouter } from 'vue-router'
import { afterEach, expect, it, vi } from 'vitest'
import type { TargetDevice, Terminal } from '@product/shared/api/terminals'
import TerminalWorkbenchView from '@product/modules/terminals/TerminalWorkbenchView.vue'

enableAutoUnmount(afterEach)

const stamp = '2026-12-01T01:08:00Z'
const android: Terminal = {
  terminal_id: 's21', installation_id: 'android-installation', terminal_type: 'android', display_name: 'S21 APK',
  service_status: 'online', acceptance_status: 'accepting', agent_version: '0.2.0', current_capability_profile_id: null,
  row_version: 1, name_version: 1, created_at: stamp, last_seen_at: stamp,
  delete: { allowed: false, refusal_code: null, refusal_message: null },
}
const linux: Terminal = {
  ...android, terminal_id: 'rk3576', installation_id: 'linux-installation', terminal_type: 'linux',
  display_name: 'RK3576', service_status: 'offline',
}
const phones: TargetDevice[] = [
  { device_id: 'samsung', display_name: '三星手机01', platform: 'android', mode: 'standalone', managing_terminal_id: 's21', row_version: 1, created_at: stamp, updated_at: stamp },
  { device_id: 'xiaomi', display_name: '小米手机01', platform: 'android', mode: 'mounted', managing_terminal_id: 'rk3576', row_version: 1, created_at: stamp, updated_at: stamp },
]

vi.mock('@product/shared/api/terminals', async importOriginal => ({
  ...await importOriginal<typeof import('@product/shared/api/terminals')>(),
  fetchTerminals: async () => ({ items: [android, linux], nextCursor: null }),
  fetchTargetDevices: async () => ({ items: phones, nextCursor: null }),
}))

it('organizes loaded terminals and phones while preserving terminal-specific actions and routing', async () => {
  const router = createRouter({
    history: createMemoryHistory(),
    routes: [
      { path: '/', component: { template: '<div />' } },
      { path: '/terminals', component: TerminalWorkbenchView },
    ],
  })
  await router.push('/terminals?terminal_id=s21')
  const page = mount(TerminalWorkbenchView, {
    attachTo: document.body,
    global: { plugins: [router], stubs: { AndroidSetupCheck: true, TerminalCapability: true, TerminalDiscoveries: true } },
  })
  await flushPromises()

  expect(page.get('.workbench-summary').text()).toContain('1/2 台在线')
  expect(page.get('.workbench-summary').text()).toContain('2 部逻辑手机')
  expect(page.get('.terminal-name-group').text()).toContain('S21 APK')
  expect(page.findAll('.terminal-tab-label').map(item => item.text())).toEqual(['概览', '存储', '维护'])
  expect(page.findAll('.phone-row')).toHaveLength(1)

  await page.get('.storage-link').trigger('click')
  await flushPromises()
  expect(page.get('.terminal-tabs [role="tab"][aria-selected="true"]').text()).toBe('存储')
  expect(page.get('.terminal-storage').isVisible()).toBe(true)

  await page.get('.all-phones-link').trigger('click')
  expect(page.get('.all-phones-link').attributes('aria-pressed')).toBe('true')
  expect(page.find('.terminal-name-group').exists()).toBe(false)
  expect(page.findAll('.phone-row')).toHaveLength(2)

  const search = page.get('input[aria-label="搜索终端名称或 ID"]')
  await search.setValue('rk3576')
  expect(page.findAll('.terminal-choice')).toHaveLength(1)
  await page.get('.terminal-choice').trigger('click')
  await flushPromises()
  expect(router.currentRoute.value.query.terminal_id).toBe('rk3576')
  expect(page.get('.terminal-name-group').text()).toContain('RK3576')
  expect(page.findAll('.terminal-tab-label').map(item => item.text())).toEqual(['概览', '存储', '维护', '日志'])
})
