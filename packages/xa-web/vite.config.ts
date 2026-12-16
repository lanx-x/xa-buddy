import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { renderSkillGuideHtml } from './scripts/renderSkillGuide'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const BUILTIN_SKILL_UIS = ['schedule', 'webhook', 'echo']

function skillGuideMarkdownPlugin(): Plugin {
  const mdPath = path.resolve(__dirname, '../../docs/SKILL_DEV_GUIDE.md')
  const buildHtml = () => renderSkillGuideHtml(fs.readFileSync(mdPath, 'utf8'))

  return {
    name: 'xa-skill-guide-md',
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
      const outDir = path.resolve(__dirname, 'dist', 'skill-dev-guide')
      fs.mkdirSync(outDir, { recursive: true })
      fs.writeFileSync(path.join(outDir, 'index.html'), buildHtml(), 'utf8')
    },
  }
}

function demoSkillsBundlePlugin(): Plugin {
  const fetchBridgeTag =
    '<script>if(window.parent&&window.parent.__xaDemoFetch){window.fetch=window.parent.__xaDemoFetch.bind(window.parent);}</script>'

  return {
    name: 'xa-demo-skills-bundle',
    closeBundle() {
      const distDir = path.resolve(__dirname, 'dist')
      const skillsRoot = path.resolve(__dirname, '../xa-server/xa-skill')
      for (const id of BUILTIN_SKILL_UIS) {
        const src = path.join(skillsRoot, `xa-skill-${id}`, 'ui', 'index.html')
        if (!fs.existsSync(src)) continue
        let html = fs.readFileSync(src, 'utf8')
        html = html
          .replace(/href="\/controls\.css"/g, 'href="../../../controls.css"')
          .replace(/src="\/panel-dialog\.js"/g, 'src="../../../panel-dialog.js"')
          .replace(/<head>/i, `<head>\n  ${fetchBridgeTag}`)
        const destDir = path.join(distDir, 'skills', id, 'ui')
        fs.mkdirSync(destDir, { recursive: true })
        fs.writeFileSync(path.join(destDir, 'index.html'), html, 'utf8')
      }
      const indexHtml = path.join(distDir, 'index.html')
      if (fs.existsSync(indexHtml)) {
        fs.copyFileSync(indexHtml, path.join(distDir, '404.html'))
      }
    },
  }
}

export default defineConfig(() => {
  const isDemo = process.env.VITE_DEMO_MODE === 'true'
  const base = process.env.VITE_BASE_PATH || '/'

  return {
    base,
    plugins: [
      react(),
      tailwindcss(),
      skillGuideMarkdownPlugin(),
      ...(isDemo ? [demoSkillsBundlePlugin()] : []),
    ],
    server: {
      port: 5173,
      proxy: {
        '/api': 'http://127.0.0.1:37891',
        '/skills': 'http://127.0.0.1:37891',
      },
    },
  }
})
