import type { RemoteSourceCatalog } from '../src/types'

const registryUrl = 'https://lanx-x.github.io/xa-buddy-registry/index.json'
const platform = 'linux-x86_64-musl'

interface RegistryEntry {
  id: string
  name: string
  description?: string
  author?: string
  icon?: string
  homepage?: string
  version: string
  keywords?: string[]
  runtime?: string
  min_server_version?: string
  assets: Record<string, { url: string; size?: number; sha256?: string }>
}

interface Registry {
  schema_version: number
  name: string
  description?: string
  updated_at?: string
  skills: RegistryEntry[]
}

export async function loadDemoRegistry(): Promise<RemoteSourceCatalog> {
  const response = await fetch(registryUrl, { signal: AbortSignal.timeout(20000) })
  if (!response.ok) throw new Error(`Registry HTTP ${response.status}`)
  const index: Registry = await response.json()
  if (index.schema_version !== 1 || !Array.isArray(index.skills) || !index.skills.length) {
    throw new Error('Invalid or empty official skill registry')
  }
  const source = {
    id: 'official', name: index.name, url: registryUrl, description: index.description,
    updated_at: index.updated_at, enabled: true, builtin: true, ok: true,
  }
  const skills = index.skills.map(({ assets, ...entry }) => {
    if (!entry.id || !entry.name || !entry.version || !assets || !Object.keys(assets).length) {
      throw new Error(`Invalid registry entry: ${entry.id}`)
    }
    const matched = [platform, 'any'].find(key => assets[key]?.url)
    const asset = matched ? assets[matched] : undefined
    return {
      ...entry,
      description: entry.description ?? '',
      keywords: entry.keywords ?? [],
      runtime: entry.runtime ? 'python' : null,
      runtime_error: entry.runtime ? '此技能需要 Python。部署时请在 .env 中设置 XA_RUNTIME=python。' : null,
      source_name: source.name,
      source_id: source.id,
      matched_platform: matched,
      supported_platforms: Object.keys(assets).sort(),
      compatible: Boolean(asset),
      download_url: asset ? new URL(asset.url, registryUrl).href : null,
      blocked_reason: !asset ? '当前平台没有安装包' :
        !/^[0-9a-f]{64}$/i.test(asset.sha256 ?? '') ? '缺少有效的安装包校验值' : null,
      sha256: asset?.sha256,
      size: asset?.size,
      installed: false,
      has_update: false,
    }
  })
  console.log(`Demo registry: ${skills.length} skills, updated ${source.updated_at}`)
  return { ...source, skills }
}
