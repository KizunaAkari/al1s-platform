import { enableAutoUnmount, flushPromises, mount } from '@vue/test-utils'
import { afterEach, expect, it, vi } from 'vitest'
import AiSettings from '@product/modules/bots/ai/AiSettings.vue'
import ImageSearchSettings from '@product/modules/bots/image-search/ImageSearchSettings.vue'
import BotSectionContent from '@product/modules/bots/BotSectionContent.vue'

const client = vi.hoisted(() => ({ get: vi.fn(), put: vi.fn(), post: vi.fn(), delete: vi.fn() }))
vi.mock('@product/shared/api/client', () => ({ apiClient: client }))
enableAutoUnmount(afterEach)

it('keeps AI dialogue and image search controls inside the shared content template', async () => {
  client.get.mockImplementation(async (path: string) => {
    if (path.includes('/image-search/')) return { data: { enabled: true, allow_private: false,
      event_ws_url: null, lens_enabled: true, saucenao_enabled: false, tracemoe_enabled: false,
      strict_consensus: false, max_results: 3, cooldown_seconds: 30, groups: [],
      commands: { lens: ['/搜图'] }, row_version: 1, connection: 'connected' } }
    if (path.includes('/settings/')) return { data: { enabled: true, event_ws_url: null, allow_private: false,
      groups: [], wake_words: [], persona: '', vision_enabled: false, stt_enabled: false, tts_mode: 'off',
      providers: {}, desired_version: 1, applied_version: 1 } }
    if (path.includes('/chat-profiles/')) return { data: { items: [] } }
    if (path.includes('/requests/')) return { data: { items: [], next_after_id: null } }
    return { data: { connected: true, desired_version: 1, applied_version: 1 } }
  })
  const chat = mount(AiSettings, { props: { serviceId: 'service' } })
  const search = mount(ImageSearchSettings, { props: { serviceId: 'service' } })
  await flushPromises()

  expect(chat.getComponent(BotSectionContent).element.tagName).toBe('FIELDSET')
  expect(chat.get('[data-field="event-url"]').exists()).toBe(true)
  await chat.get('[data-ai-tab="groups"]').trigger('click')
  expect(chat.get('#ai-panel-groups').isVisible()).toBe(true)

  expect(search.getComponent(BotSectionContent).element.tagName).toBe('DIV')
  await search.get('#image-search-tab-search').trigger('click')
  expect(search.get('.bot-section-header h3').text()).toBe('搜索引擎')
  expect(search.get('.bot-section-card').text()).toContain('Google Lens')
})
