import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import type { WyomingInfo } from './types'

type ProbeResult = { info?: WyomingInfo; models?: string[] }
type Request = {
  provider: 'wyoming' | 'openai'
  endpoint: string
  api_key?: string | null
}

// One lifecycle per service. Discovery never writes to the editable settings.
export function useVoiceProbe(
  address: string,
  refreshKey: number,
  provider: Request['provider'] = 'wyoming',
  apiKey?: string | null,
) {
  const endpoint = address.trim()
  const request = useMemo<Request>(() => (
    provider === 'openai' ? { provider, endpoint, api_key: apiKey ?? null } : { provider, endpoint }
  ), [endpoint, provider, apiKey, refreshKey])
  const [state, setState] = useState<{
    request: Request
    loading: boolean
    result?: ProbeResult
    error?: string
  }>()
  const active = useRef<AbortController | null>(null)
  const timer = useRef<number | undefined>(undefined)

  const run = useCallback(async () => {
    if (!request.endpoint) return
    window.clearTimeout(timer.current)
    active.current?.abort()
    const controller = new AbortController()
    active.current = controller
    setState(prev => ({
      request, loading: true, result: prev?.request === request ? prev.result : undefined,
    }))
    try {
      const response = await fetch('/api/v1/voice/probe', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(request),
        signal: controller.signal,
      })
      const data = await response.json().catch(() => ({}))
      if (!response.ok) throw new Error(data.error || `HTTP ${response.status}`)
      if (request.provider === 'wyoming' ? !data.info : !Array.isArray(data.models)) {
        throw new Error('服务未返回有效的模型信息')
      }
      if (!controller.signal.aborted) setState({ request, loading: false, result: data })
    } catch (error) {
      if (!controller.signal.aborted) {
        setState({ request, loading: false, error: error instanceof Error ? error.message : '请求失败' })
      }
    }
  }, [request])

  useEffect(() => {
    // Never send credentials automatically while editing an OpenAI endpoint.
    if (request.endpoint && request.provider === 'wyoming') {
      timer.current = window.setTimeout(run, 450)
    }
    return () => {
      window.clearTimeout(timer.current)
      active.current?.abort()
    }
  }, [request, run])

  const current = state?.request === request ? state : undefined
  return { ...current, run, enabled: !!endpoint }
}
