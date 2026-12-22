import { test, expect, type Page } from '@playwright/test'

function collectRuntimeErrors(page: Page): string[] {
  const errors: string[] = []
  page.on('pageerror', (error) => errors.push(`pageerror: ${error.message}`))
  page.on('console', (message) => {
    if (message.type() === 'error') errors.push(`console.error: ${message.text()}`)
  })
  return errors
}

for (const theme of ['light', 'dark']) {
  test(`voice services form and xa-voice admin modal work in ${theme} mode`, async ({ page }) => {
    const errors = collectRuntimeErrors(page)
    await page.addInitScript((t) => localStorage.setItem('xa-theme', t), theme)
    await page.goto('./')
    await expect(page.locator('html')).toHaveAttribute('data-theme', theme)

    // Navigate to Settings
    await page.locator('aside.xa-sidebar').getByRole('button', { name: /设置/ }).click()
    await expect(page.getByRole('heading', { name: '语音服务' })).toBeVisible()

    // Open xa-voice Admin Modal -> check zero loaded models -> add custom wake word -> load/unload model
    await page.getByRole('button', { name: '管理 xa-voice' }).click()
    await expect(page.getByRole('heading', { name: 'xa-voice 引擎管理' })).toBeVisible()
    await expect(page.getByText('已加载 0 个模型')).toBeVisible()

    // Load builtin KWS model and verify count becomes 1, then unload back to 0
    await page.getByRole('button', { name: '加载', exact: true }).first().click()
    await expect(page.getByText('已加载 1 个模型')).toBeVisible()
    await page.getByRole('button', { name: '卸载释放', exact: true }).first().click()
    await expect(page.getByText('已加载 0 个模型')).toBeVisible()

    // Switch to Wake Words tab & add a new wake word
    await page.getByRole('button', { name: '唤醒词与测试' }).click()
    await page.getByPlaceholder('例如：你好小智、贾维斯').fill('小伴同学')
    await page.getByRole('button', { name: '添加', exact: true }).click()
    await expect(page.getByText('小伴同学', { exact: true })).toBeVisible()

    // Switch to ASR Hotwords tab
    await page.getByRole('button', { name: 'ASR 热词' }).click()
    await expect(page.getByText('已启用技能自动同步热词（只读）')).toBeVisible()

    // Close modal
    await page.getByRole('button', { name: '关闭对话框' }).click()

    // Switch main form to Custom Voice Input, probe KWS, verify newly added wake word appears
    await page.getByRole('button', { name: '自定义语音输入' }).click()
    await page.getByRole('button', { name: '测试连接并刷新词表' }).click()
    await expect(page.getByText('小伴同学', { exact: true })).toBeVisible()
    await page.getByRole('button', { name: '保存并应用' }).click()
    await expect(page.getByText('语音服务配置已保存并应用')).toBeVisible()

    expect(errors).toEqual([])
  })
}
