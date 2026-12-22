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
  test(`empty voice addresses offer xa-voice defaults in ${theme} mode`, async ({ page }) => {
    if (theme === 'dark') await page.setViewportSize({ width: 360, height: 780 })
    await page.addInitScript(t => localStorage.setItem('xa-theme', t), theme)
    await page.goto('./#/voice')
    await page.getByRole('button', { name: '独立识别' }).click()
    await page.locator('#voice-tts-provider').selectOption('wyoming')
    const restore = page.getByRole('button', { name: /^使用默认值/ })
    for (const [service, port] of Object.entries({ kws: 10400, vad: 10700, asr: 10300, tts: 10200, admin: 37900 })) {
      if (service === 'admin') {
        await page.locator('.xa-voice nav').getByText('模型管理').click()
        await page.getByRole('button', { name: '连接设置', exact: true }).click()
      }
      const input = page.locator(`#voice-${service}`)
      await input.clear()
      await restore.click()
      await expect(input).toHaveValue(`${service === 'admin' ? 'http' : 'tcp'}://xa-voice:${port}`)
      await expect(restore).toHaveCount(0)
    }
    await page.locator('.xa-voice nav').getByText('语音配置').click()
    await page.locator('#voice-tts-provider').selectOption('open_ai')
    await page.locator('#voice-tts').clear()
    await expect(restore).toHaveCount(0)
  })

  test(`add online and local wake models in ${theme} mode`, async ({ page }) => {
    if (theme === 'dark') await page.setViewportSize({ width: 360, height: 780 })
    await page.addInitScript(t => localStorage.setItem('xa-theme', t), theme)
    await page.goto('./#/voice/wake')
    const add = page.getByRole('button', { name: '添加', exact: true })
    const dialog = page.getByRole('dialog', { name: '添加预训练专词模型' })
    await add.click()
    await expect(dialog.getByText('下载并添加')).toBeDisabled()
    await dialog.getByRole('radio', { name: /Hey Jarvis/ }).check()
    await dialog.getByText('下载并添加').click()
    await expect(dialog).toBeHidden()
    await expect(page.getByRole('checkbox', { name: /Hey Jarvis/ })).toBeVisible()
    await add.click()
    await expect(dialog.getByRole('radio', { name: /Hey Jarvis/ })).toBeDisabled()
    await dialog.getByText('本地上传').click()
    await dialog.locator('input[type=file]').setInputFiles({
      name: 'hello.onnx', mimeType: 'application/octet-stream', buffer: Buffer.from('demo'),
    })
    await dialog.getByText('上传并添加').click()
    await expect(dialog).toBeHidden()
    await expect(page.getByRole('checkbox', { name: /hello/ })).toBeVisible()
  })

  test(`download fills only the current model background in ${theme} mode`, async ({ page }) => {
    await page.addInitScript(t => localStorage.setItem('xa-theme', t), theme)
    await page.goto('./#/voice')
    await page.evaluate(() => {
      const original = window.fetch.bind(window)
      window.fetch = async (input, init) => {
        const res = await original(input, init)
        if (input !== '/api/v1/voice/admin/models') return res
        const data = await res.json()
        data.models[1].disk_state = 'downloading'
        data.models[1].download_progress = {
          stage: 'downloading', downloaded_bytes: 4096, total_bytes: 10240, percent: 40,
        }
        return Response.json(data)
      }
    })
    await page.getByRole('navigation', { name: '语音服务视图' }).getByText('模型管理').click()
    const row = page.locator('article').filter({ hasText: '下载中 40.0%' })
    await expect(row).toHaveCSS('background-size', '40% 100%')
    await expect(row).toHaveCSS('background-image', /linear-gradient/)
    await expect(row.locator('progress')).toHaveCount(0)
    await expect(page.locator('.xa-voice article').first()).toHaveCSS('background-image', 'none')
  })

  test(`voice configuration and local models work in ${theme} mode`, async ({ page }) => {
    const errors = collectRuntimeErrors(page)
    await page.addInitScript((t) => localStorage.setItem('xa-theme', t), theme)
    await page.goto('./')
    await expect(page.locator('html')).toHaveAttribute('data-theme', theme)

    await page.locator('aside.xa-sidebar').getByRole('button', { name: '语音服务' }).click()
    await expect(page.getByRole('heading', { name: '语音服务' })).toBeVisible()
    const views = page.getByRole('navigation', { name: '语音服务视图' })
    const save = page.getByRole('button', { name: '保存并应用' })
    await expect(save).toBeHidden()
    const scheme = page.getByRole('group', { name: '语音识别方案' })
    await expect(scheme.getByRole('button', { name: '原厂识别' })).toHaveAttribute('aria-pressed', 'true')
    await scheme.getByRole('button', { name: '独立识别' }).click()
    await expect(save).toBeEnabled()
    await views.getByText('模型管理').click()
    await expect(page).toHaveURL(/#\/voice\/models$/)
    const search = page.getByRole('searchbox', { name: '搜索模型' })
    await search.fill('kws-wenetspeech')
    await expect(page.locator('.xa-voice article')).toHaveCount(1)

    // Load builtin KWS model and verify count becomes 1, then unload back to 0
    await page.getByRole('button', { name: '加载', exact: true }).click()
    await expect(page.locator('.xa-voice article')).toContainText('已加载')
    await page.getByRole('button', { name: /^卸载/ }).click()
    await expect(page.locator('.xa-voice article')).toContainText('未加载')
    await search.fill('nonexistent')
    await page.getByRole('button', { name: '清除筛选' }).click()
    await expect(search).toHaveValue('')

    // Applying connection settings must not publish the pending input mode.
    await page.getByRole('button', { name: '连接设置', exact: true }).click()
    await page.getByLabel(/管理地址/).fill('http://example.local:37900')
    await page.getByRole('button', { name: '保存并连接' }).click()
    await expect.poll(() => page.evaluate(async () => {
      const { settings } = await (await fetch('/api/v1/voice/config')).json()
      return [settings.input_mode, settings.xa_voice_admin.url]
    })).toEqual(['factory', 'http://example.local:37900'])

    // Switch to Wake Words tab & add a new wake word
    await views.getByText('唤醒词').click()
    await page.getByPlaceholder('例如：你好小智、贾维斯').fill('小伴同学')
    await page.getByRole('button', { name: '添加唤醒词', exact: true }).click()
    await expect(page.getByText('小伴同学', { exact: true })).toBeVisible()

    await views.getByText('识别热词').click()
    await expect(page.locator('.xa-voice textarea')).toBeVisible()
    await views.getByText('语音配置').click()
    await expect(page.getByRole('button', { name: '独立识别' })).toHaveAttribute('aria-pressed', 'true')
    await expect(page.getByText('小伴同学', { exact: true })).toBeVisible()
    await save.click()
    await expect(page.getByText('语音服务配置已保存并应用')).toBeVisible()
    await expect(save).toBeHidden()

    expect(errors).toEqual([])
  })

  test(`voice navigation fits mobile screens in ${theme} mode`, async ({ page }) => {
    await page.setViewportSize({ width: 360, height: 780 })
    await page.addInitScript(t => localStorage.setItem('xa-theme', t), theme)
    await page.goto('./')
    await page.getByRole('button', { name: '语音', exact: true }).click()
    const views = page.getByRole('navigation', { name: '语音服务视图' })
    for (const name of ['语音配置', '模型管理', '唤醒词', '识别热词']) {
      await views.getByText(name).click()
      await expect(views.getByText(name)).toHaveAttribute('aria-current', 'page')
      if (name === '语音配置') {
        await page.getByRole('button', { name: '独立识别' }).click()
        const save = await page.getByRole('button', { name: '保存并应用' }).boundingBox()
        const nav = await page.locator('nav.xa-sidebar').boundingBox()
        expect(save!.y + save!.height).toBeLessThan(nav!.y)
      }
      if (name === '模型管理') await expect(page.getByRole('searchbox')).toBeVisible()
      await expect.poll(() => page.locator('main').evaluate(el => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1)
    }
    await page.goBack()
    await expect(views.getByText('唤醒词')).toHaveAttribute('aria-current', 'page')
  })
}

test('Wyoming discovery preserves a manual speaker and unrelated edits', async ({ page }) => {
  await page.goto('./#/voice')
  await page.getByLabel('语音合成服务', { exact: true }).selectOption('wyoming')
  const model = page.getByRole('combobox', { name: '合成模型' })
  await model.selectOption('tts-kokoro-multi-lang-v1_1')
  const speaker = page.getByRole('combobox', { name: '音色', exact: true })
  await expect(speaker.locator('optgroup option')).toHaveCount(103)
  await speaker.selectOption('__custom__')
  const manual = page.getByLabel('手动输入音色编号')
  await manual.fill('custom-01')
  await page.getByLabel('Wyoming TTS 地址').fill('tcp://example.local:10200')
  await page.getByLabel('连续对话').check()
  await expect(model).toHaveValue('tts-kokoro-multi-lang-v1_1')
  await expect(manual).toHaveValue('custom-01')
  await expect(page.getByLabel('连续对话')).toBeChecked()
})

test('wake test shows a hit and ends automatically', async ({ page }) => {
  await page.clock.install()
  await page.goto('./#/voice/wake')
  const start = page.getByRole('button', { name: '开始测试' })
  const word = page.getByRole('checkbox', { name: /你好小智/ })
  await expect(start).toBeDisabled()
  await expect(page.getByText('请至少勾选一个唤醒词，再开始测试。')).toBeVisible()
  await word.check()
  await expect(start).toBeEnabled()
  await word.uncheck()
  await expect(start).toBeDisabled()
  await word.check()
  await start.click()
  await expect(page.getByText(/剩余 \d+ 秒/)).toBeVisible()
  await page.clock.fastForward(2000)
  await expect(page.getByText(/✓ 命中/)).toBeVisible()
  await expect(page.getByRole('log')).toContainText('你好小智')
  await page.clock.fastForward(30000)
  await expect(page.getByRole('button', { name: /开始测试|重新测试/ })).toBeEnabled()
  await expect(page.getByRole('button', { name: '停止测试' })).toHaveCount(0)
})

test('independent recognition shows monitoring mic status with details popover', async ({ page }) => {
  await page.goto('./#/')
  await expect(page.getByRole('button', { name: '麦克风状态：监听唤醒词' })).toBeVisible()
  await page.goto('./#/voice')
  await page.getByRole('button', { name: '独立识别' }).click()
  await page.getByRole('button', { name: '保存并应用' }).click()
  await expect(page.getByRole('button', { name: '保存并应用' })).toHaveCount(0)
  await page.goto('./#/')
  const micBtn = page.getByRole('button', { name: '麦克风状态：监听唤醒词' })
  await expect(micBtn).toBeVisible()
  await micBtn.click()
  const tip = page.getByRole('tooltip')
  await expect(tip).toContainText('独立识别')
  await expect(tip).toContainText('等待唤醒')
  await expect(tip).toContainText('持续采集')
  await expect(tip).toContainText('正在发送至语音服务器')
})
