import { flushPromises, mount } from '@vue/test-utils'
import { ElMessageBox } from 'element-plus'
import { afterEach, expect, it, vi } from 'vitest'
import TaskHistoryCleanup from '@product/modules/tasks/TaskHistoryCleanup.vue'
import { deleteTaskHistory, type TaskHistoryItem } from '@product/shared/api/tasks'

vi.mock('@product/shared/api/tasks', () => ({ deleteTaskHistory: vi.fn() }))
afterEach(() => { vi.restoreAllMocks(); vi.clearAllMocks() })

it('supports ranges and whole loaded history, honoring eligibility and one confirmation', async () => {
  const tasks = Array.from({ length: 103 }, (_, i) => ({ task_id: 'task-' + i, row_version: 7,
    name: '任务 ' + i, delete: { allowed: i !== 0 } })) as TaskHistoryItem[]
  const wrapper = mount(TaskHistoryCleanup, { props: { tasks, disabled: false }, global: { stubs: {
    ElDialog: { props: ['modelValue'], template: '<aside v-if="modelValue"><slot/><slot name="footer"/></aside>' },
  } } })
  const confirm = vi.spyOn(ElMessageBox, 'confirm').mockRejectedValueOnce('cancel').mockResolvedValue('confirm')
  try {
    await wrapper.get('button').trigger('click')
    const dialog = wrapper.get('aside')
    const button = (name: string) => dialog.findAll('button').find(item => item.text().includes(name))!
    await dialog.get('input[placeholder]').setValue('3-5、5、9')
    await button('选择范围').trigger('click')
    expect(button('删除选中').text()).toContain('4')
    await button('删除选中').trigger('click'); await flushPromises()
    expect(deleteTaskHistory).not.toHaveBeenCalled()
    await dialog.get('label[aria-label="全选已加载"] input').setValue(true)
    expect(button('删除选中').text()).toContain('102')
    await button('删除选中').trigger('click'); await flushPromises()
    expect(confirm).toHaveBeenCalledTimes(2)
    expect(vi.mocked(deleteTaskHistory).mock.calls.map(([task]) => task.task_id)).toEqual(tasks.slice(1).map(t => t.task_id))
    expect(wrapper.emitted('updated')).toHaveLength(1)
    expect(dialog.get('h3').text()).toBe('已删除 102 条任务历史')
    expect(dialog.get('.cleanup-selection').isVisible()).toBe(false)
    expect(dialog.findAll('button').filter(item => item.isVisible()).map(item => item.text())).toEqual(['完成'])
  } finally { wrapper.unmount() }
})

it('shows only unconfirmed entries and retains them for manual reselection', async () => {
  const tasks = ['已删除的任务', '仍需核对的任务'].map((name, index) => ({
    task_id: `task-${index}`, row_version: 7, name, created_at: '2026-12-04T17:19:00Z',
    delete: { allowed: true },
  })) as TaskHistoryItem[]
  const wrapper = mount(TaskHistoryCleanup, { props: { tasks, disabled: false }, global: { stubs: {
    ElDialog: { props: ['modelValue'], template: '<aside v-if="modelValue"><slot/><slot name="footer"/></aside>' },
  } } })
  vi.spyOn(ElMessageBox, 'confirm').mockResolvedValue('confirm')
  vi.mocked(deleteTaskHistory).mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error('network error'))
  try {
    await wrapper.get('button').trigger('click')
    const dialog = wrapper.get('aside')
    const button = (name: string) => dialog.findAll('button').find(item => item.text().includes(name))!
    await dialog.get('label[aria-label="全选已加载"] input').setValue(true)
    await button('删除选中').trigger('click')
    await flushPromises()

    const failures = dialog.get('[aria-label="未确认删除的任务"]')
    expect(dialog.get('h3').text()).toBe('已删除 1 条任务历史')
    expect(failures.findAll('li')).toHaveLength(1)
    expect(failures.text()).toContain('仍需核对的任务')
    expect(failures.text()).not.toContain('已删除的任务')
    expect(failures.text()).toContain('未确认删除成功')
    expect(dialog.text()).not.toContain('后续批次')
    await button('返回选择').trigger('click')
    expect(dialog.get('.cleanup-selection').isVisible()).toBe(true)
    expect(button('删除选中').text()).toContain('1')
    expect(deleteTaskHistory).toHaveBeenCalledTimes(2)
  } finally { wrapper.unmount() }
})
