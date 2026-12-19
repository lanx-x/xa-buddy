import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { loadDemoPanels } from './scripts/demoPanels'
import { loadDemoRegistry } from './scripts/demoRegistry'
import { renderSkillGuideHtml } from './scripts/renderSkillGuide'

const __dirname = path.dirname(fileURLToPath(import.meta.url))

function skillGuideMarkdownPlugin(): Plugin {
  const mdPath = path.resolve(__dirname, '../../docs/SKILL_DEV_GUIDE.md')
  const buildHtml = () => renderSkillGuideHtml(fs.readFileSync(mdPath, 'utf8'))
  let outDir = path.resolve(__dirname, 'dist')

  return {
    name: 'xa-skill-guide-md',
    configResolved(config) {
      outDir = path.resolve(config.build.outDir)
    },
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const url = (req.url || '').split('?')[0]
        if (url !== '/skill-dev-guide' && url !== '/skill-dev-guide/') {
          return next()
        }
        if (!fs.existsSync(mdPath)) return next()
        res.setHeader('Content-Type', 'text/html; charset=utf-8')
        res.end(buildHtml())
      })
    },
    closeBundle() {
      if (!fs.existsSync(mdPath)) return
      const guideDir = path.join(outDir, 'skill-dev-guide')
      fs.mkdirSync(guideDir, { recursive: true })
      fs.writeFileSync(path.join(guideDir, 'index.html'), buildHtml(), 'utf8')
    },
  }
}

function demoFallbackPlugin(): Plugin {
  let outDir = path.resolve(__dirname, 'dist')

  return {
    name: 'xa-demo-fallback',
    configResolved(config) {
      outDir = path.resolve(config.build.outDir)
    },
    closeBundle() {
      const indexHtml = path.join(outDir, 'index.html')
      if (fs.existsSync(indexHtml)) {
        fs.copyFileSync(indexHtml, path.join(outDir, '404.html'))
      }
    },
  }
}

export default defineConfig(async () => {
  const isDemo = process.env.VITE_DEMO_MODE === 'true'
  const base = process.env.VITE_BASE_PATH || '/'

  const registry = isDemo ? await loadDemoRegistry() : undefined
  const panels = registry ? await loadDemoPanels(registry, base) : undefined
  const demoAssets: Plugin = {
    name: 'xa-demo-panels',
    generateBundle() {
      for (const [fileName, source] of panels?.assets ?? []) {
        this.emitFile({ type: 'asset', fileName, source })
      }
    },
  }

  return {
    base,
    build: {
      outDir: process.env.VITE_BUILD_OUT_DIR || 'dist',
      emptyOutDir: true,
    },
    define: registry && panels ? {
      __DEMO_REGISTRY__: JSON.stringify(registry),
      __DEMO_INSTALLED__: JSON.stringify(panels.installed),
    } : {},
    plugins: [
      react(),
      tailwindcss(),
      skillGuideMarkdownPlugin(),
      ...(isDemo ? [demoAssets, demoFallbackPlugin()] : []),
    ],
    server: {
      port: 5173,
      proxy: {
        '/api': 'http://127.0.0.1:37890',
        '/skills': 'http://127.0.0.1:37890',
      },
    },
  }
})
