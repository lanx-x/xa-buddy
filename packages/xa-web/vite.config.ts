import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const BUILTIN_SKILL_UIS = ['music', 'radio', 'schedule', 'llm', 'webhook', 'echo']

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
    plugins: [react(), tailwindcss(), ...(isDemo ? [demoSkillsBundlePlugin()] : [])],
    server: {
      port: 5173,
      proxy: {
        '/api': 'http://127.0.0.1:37891',
        '/skills': 'http://127.0.0.1:37891',
      },
    },
  }
})
