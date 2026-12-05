import { flushPromises, mount } from '@vue/test-utils'
import { expect, it, vi } from 'vitest'
import TaskDetailsDrawer from '@product/modules/tasks/TaskDetailsDrawer.vue'
import { apiClient } from '@product/shared/api/client'
import type { AttemptDetail } from '@product/shared/api/task-details'

it('previews one execution screenshot at a time without using the download route', async () => {
  const attempt: AttemptDetail = {
    attempt_id: 'attempt', execution_id: 'execution', attempt_no: 1, status: 'ended', result: 'success',
    error_code: null, failure_phase: null, confirmed: false, expired: false, no_screenshot: false,
    details: [], screenshots: [
      { artifact_id: 'first', file_name: '探险.png' },
      { artifact_id: 'second', file_name: '邮箱.png' },
    ],
  }
  const get = vi.spyOn(apiClient, 'get')
    .mockResolvedValueOnce({ data: { items: [attempt], next_cursor: null } })
    .mockResolvedValue({ data: new Blob(['screenshot']) })
  const revoke = vi.spyOn(URL, 'revokeObjectURL')
  const wrapper = mount(TaskDetailsDrawer, {
    props: { modelValue: true, task: { task_id: 'task', name: '无体力日常' } },
    global: { stubs: {
      ElDrawer: { template: '<aside><slot /></aside>' },
      TaskLineupWorkspace: true,
    } },
  })
  try {
    await flushPromises()
    expect(wrapper.findAll('[data-screenshot-row]')).toHaveLength(2)
    expect(get).toHaveBeenCalledTimes(1)
    await wrapper.get('button[aria-label="预览执行截图：探险.png"]').trigger('click')
    await flushPromises()
    expect(get).toHaveBeenLastCalledWith('/tasks/task/attempts/attempt/screenshots/first', {
      responseType: 'blob', params: { preview: true },
    })
    const first = wrapper.get('img[alt="探险.png"]').attributes('src')
    expect(first).toMatch(/^blob:/)
    expect(wrapper.get('button[aria-label="下载执行截图：探险.png"]').exists()).toBe(true)

    await wrapper.get('button[aria-label="预览执行截图：邮箱.png"]').trigger('click')
    await flushPromises()
    expect(get).toHaveBeenLastCalledWith('/tasks/task/attempts/attempt/screenshots/second', {
      responseType: 'blob', params: { preview: true },
    })
    expect(wrapper.findAll('img').map(img => img.attributes('alt'))).toEqual(['邮箱.png'])
    expect(revoke).toHaveBeenCalledWith(first)

    const second = wrapper.get('img').attributes('src')
    await wrapper.setProps({ modelValue: false })
    expect(wrapper.find('img').exists()).toBe(false)
    expect(revoke).toHaveBeenCalledWith(second)
  } finally {
    wrapper.unmount()
    vi.restoreAllMocks()
  }
})
