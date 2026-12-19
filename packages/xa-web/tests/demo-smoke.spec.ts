import { test, expect, type Page } from '@playwright/test'

function collectRuntimeErrors(page: Page): string[] {
  const errors: string[] = []
  page.on('pageerror', (error) => errors.push(`pageerror: ${error.message}`))
  page.on('console', (message) => {
    if (message.type() === 'error') errors.push(`console.error: ${message.text()}`)
  })
  return errors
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
