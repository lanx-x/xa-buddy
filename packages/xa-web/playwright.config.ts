import { defineConfig, devices } from '@playwright/test'

const configuredBase = process.env.VITE_BASE_PATH || '/'
const basePath = configuredBase.endsWith('/') ? configuredBase : `${configuredBase}/`
const port = Number(process.env.XA_DEMO_SMOKE_PORT || 4173)
const baseURL = `http://127.0.0.1:${port}${basePath}`

export default defineConfig({
  testDir: './tests',
  testMatch: '**/*.spec.ts',
  fullyParallel: false,
  workers: 1,
  forbidOnly: Boolean(process.env.CI),
  retries: process.env.CI ? 1 : 0,
  reporter: process.env.CI ? [['github'], ['list']] : 'list',
  timeout: 30_000,
  use: {
    baseURL,
    trace: 'retain-on-failure',
  },
  projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'] } }],
  webServer: {
    command: `VITE_BASE_PATH=${basePath} npm run preview -- --host 127.0.0.1 --port ${port} --strictPort`,
    url: baseURL,
    reuseExistingServer: !process.env.CI,
    timeout: 60_000,
  },
})
