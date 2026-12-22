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
  test(`microphone states in ${theme} mode`, async ({ page }) => {
    await page.addInitScript(t => localStorage.setItem('xa-theme', t), theme)
    await page.goto('./')
    await expect(page.locator('html')).toHaveAttribute('data-theme', theme)
    const status = page.getByText('麦克风状态', { exact: true }).first().locator('..')
    await expect(status).toContainText('监听唤醒词')
    await page.evaluate(() => {
      const fetch = window.fetch.bind(window)
      window.fetch = async (input, init) => {
        const response = await fetch(input, init)
        if (input !== '/api/v1/devices') return response
        const devices = await response.json()
        const state = document.body.dataset.mic
        devices[0].mic_recording = state === 'recording'
        devices[0].mic_muted = state === 'muted' ? true : false
        devices[0].voice_interaction_state = state
        return Response.json(devices)
      }
    })
    for (const [state, label] of [['recording', '录音中'], ['muted', '已禁用'], ['idle', '监听唤醒词']]) {
      await page.evaluate(s => { document.body.dataset.mic = s }, state)
      await expect(status).toContainText(label)
    }
  })
}

test('demo console loads every main tab without runtime errors', async ({ page }) => {
  const errors = collectRuntimeErrors(page)

  await page.goto('./')
  await expect(page.getByText('DEMO', { exact: true })).toBeVisible()
  await expect(page.getByRole('heading', { name: '音箱管理' })).toBeVisible()
  await expect(page.getByText('客厅小爱音箱 Pro')).toBeVisible()

  const sidebar = page.locator('aside.xa-sidebar')

  await sidebar.getByRole('button', { name: /技能中心/ }).click()
  await expect(page.getByRole('heading', { name: '技能中心' })).toBeVisible()

  const panelButton = sidebar.locator('.xa-panel-links button').first()
  await expect(panelButton).toBeVisible()
  await panelButton.click()
  const panelFrame = page.locator('iframe.xa-skill-frame')
  await expect(panelFrame).toBeVisible()
  await expect(page.frameLocator('iframe.xa-skill-frame').locator('body')).not.toBeEmpty()

  await sidebar.getByRole('button', { name: /音箱管理/ }).click()
  await expect(page.getByRole('heading', { name: '音箱管理' })).toBeVisible()

  await sidebar.getByRole('button', { name: /设置/ }).click()
  await expect(page.getByRole('heading', { name: '设置' })).toBeVisible()
  await expect(page.getByPlaceholder('http://192.168.1.10:37890')).toHaveValue(
    'http://192.168.1.10:37890',
  )

  await sidebar.getByRole('button', { name: /运行日志/ }).click()
  await expect(page.getByRole('heading', { name: '运行日志' })).toBeVisible()

  expect(errors).toEqual([])
})
