import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { fileURLToPath } from 'node:url'
import type { RemoteSourceCatalog, SkillSummary } from '../src/types'

// Only these skill IDs are preinstalled. New catalog entries remain installable
// examples in the repository tab but never change the initial installed set.
const presetIds = ['llm', 'music', 'radio', 'rules', 'schedule', 'wol', 'gua-skill']

interface PackageManifest {
  id: string
  version: string
  ui_dir?: string
  triggers?: Partial<SkillSummary['triggers']>
  permissions?: string[]
  config_schema?: SkillSummary['config_schema']
}

const bridge = `<script>
  // Install the bridge before the skill's own scripts run. Never contact
  // a real skill server from the static Demo.
  const demoParent = window.parent;
  window.fetch = (...args) => demoParent.__xaDemoFetch
    ? demoParent.__xaDemoFetch(...args)
    : Promise.resolve(new Response('{"error":"Demo panel must be opened from the console"}', {status: 503}));
  if (demoParent !== window && demoParent.__xaDemoFetch) {
    window.EventSource = class extends demoParent.EventSource {
      constructor(...args) {
        super(...args);
        window.addEventListener('pagehide', () => this.close(), {once: true});
      }
    };
  } else {
    window.EventSource = class extends EventTarget { close() {} };
  }
</script>`

export async function loadDemoPanels(registry: RemoteSourceCatalog, base: string) {
  const assets = new Map<string, Buffer>()
  const installed = await Promise.all(presetIds.map(async id => {
    const entry = registry.skills.find(s => s.id === id)
    if (!entry?.download_url || !entry.sha256 || !/^[a-f0-9]{64}$/i.test(entry.sha256)) {
      throw new Error(`Demo preset ${id} has no verified release in the official registry`)
    }
    const response = await fetch(entry.download_url, { signal: AbortSignal.timeout(120000) })
    if (!response.ok) throw new Error(`Demo preset ${id}: HTTP ${response.status}`)
    const bytes = Buffer.from(await response.arrayBuffer())
    if (createHash('sha256').update(bytes).digest('hex') !== entry.sha256.toLowerCase()) {
      throw new Error(`Demo preset ${id}: release SHA-256 mismatch`)
    }
    const { manifest, files } = JSON.parse(execFileSync('python3', [
      fileURLToPath(new URL('./demoPackage.py', import.meta.url)),
    ], { input: bytes, maxBuffer: 64 * 1024 * 1024, encoding: 'utf8' })) as {
      manifest: PackageManifest
      files: Record<string, string>
    }
    if (manifest.id !== id || manifest.version !== entry.version) {
      throw new Error(`Demo preset ${id}: release manifest does not match registry version ${entry.version}`)
    }
    // Retain relative assets in the released UI directory. Adapt only shared
    // root-relative resources for GitHub Pages' repository base path.
    const prefix = `demo-skills/${id}/`
    for (const [name, encoded] of Object.entries(files)) {
      let content = Buffer.from(encoded, 'base64')
      if (name.endsWith('.html')) {
        const html = content.toString('utf8')
          .replace(/(["'])\/(controls\.css|panel-dialog\.js)\1/g, (_, quote, file) => `${quote}${base}${file}${quote}`)
          .replace(/<head\b[^>]*>/i, head => head + bridge)
        content = Buffer.from(html)
      }
      assets.set(prefix + name, content)
    }
    const permissions = [...new Set(manifest.permissions ?? [])].sort()
    return {
      id, name: entry.name, description: entry.description, icon: entry.icon,
      version: entry.version, runtime: entry.runtime, source: 'registry',
      enabled: true, status: 'running',
      ui_mount: manifest.ui_dir ? `${base}${prefix}index.html` : null,
      api_mount: `/skills/${id}/api/`,
      triggers: { priority: 0, keywords: [], regex: [], events: [], wake_words: [], ...manifest.triggers },
      config_schema: manifest.config_schema,
      permissions, granted_permissions: [...permissions],
    } satisfies SkillSummary
  }))
  console.log(`Demo presets: ${installed.map(s => s.id + '@' + s.version).join(', ')}`)
  return { installed, assets }
}
