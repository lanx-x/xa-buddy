import type { DeviceSummary } from './types'

export interface JsonSchemaProperty {
  type?: string
  title?: string
  description?: string
  default?: unknown
  enum?: string[]
  items?: JsonSchemaProperty
  properties?: Record<string, JsonSchemaProperty>
}

interface Props {
  schema: JsonSchemaProperty
  value: Record<string, unknown>
  onChange: (next: Record<string, unknown>) => void
  devices: DeviceSummary[]
}

function defaultForSchema(prop: JsonSchemaProperty): unknown {
  if (prop.default !== undefined) return prop.default
  switch (prop.type) {
    case 'boolean':
      return false
    case 'integer':
    case 'number':
      return 0
    case 'array':
      return []
    case 'object': {
      const obj: Record<string, unknown> = {}
      if (prop.properties) {
        for (const [k, sub] of Object.entries(prop.properties)) {
          obj[k] = defaultForSchema(sub)
        }
      }
      return obj
    }
    default:
      return ''
  }
}

export default function SchemaForm({ schema, value, onChange, devices }: Props) {
  const properties = schema.properties ?? {}
  const entries = Object.entries(properties)

  if (entries.length === 0) {
    return (
      <div className="text-sm text-slate-500 py-4 text-center bg-slate-50 rounded-xl border border-dashed border-slate-200">
        该 Skill 未声明可视化表单 Schema，请切换到「高级 JSON」模式编辑。
      </div>
    )
  }

  const updateKey = (key: string, val: unknown) => {
    onChange({ ...value, [key]: val })
  }

  const inputCls =
    'w-full px-3.5 py-2 rounded-xl bg-white border border-slate-200 text-sm text-slate-800 placeholder:text-slate-400 focus:outline-none focus:ring-2 focus:ring-indigo-500/30 focus:border-indigo-400 transition'

  const renderScalarField = (
    key: string,
    prop: JsonSchemaProperty,
    current: unknown,
    setVal: (v: unknown) => void,
  ) => {
    const label = prop.title || key

    if (prop.type === 'boolean') {
      return (
        <label
          key={key}
          className="flex items-start gap-3 p-3.5 rounded-xl bg-slate-50/80 border border-slate-200/80 cursor-pointer hover:bg-indigo-50/30 transition"
        >
          <input
            type="checkbox"
            checked={Boolean(current ?? prop.default ?? false)}
            onChange={(e) => setVal(e.target.checked)}
            className="mt-0.5 w-4 h-4 rounded accent-indigo-600"
          />
          <div>
            <div className="text-sm font-medium text-slate-800">{label}</div>
            {prop.description && (
              <div className="text-xs text-slate-500 mt-0.5">{prop.description}</div>
            )}
          </div>
        </label>
      )
    }

    if (prop.enum && prop.enum.length > 0) {
      return (
        <div key={key} className="space-y-1.5">
          <label className="block text-xs font-semibold text-slate-700">{label}</label>
          <select
            value={String(current ?? prop.default ?? prop.enum[0])}
            onChange={(e) => setVal(e.target.value)}
            className={inputCls}
          >
            {prop.enum.map((opt) => (
              <option key={opt} value={opt}>
                {opt}
              </option>
            ))}
          </select>
          {prop.description && <p className="text-[11px] text-slate-500">{prop.description}</p>}
        </div>
      )
    }

    if (key === 'default_device_id' || key === 'via_device_id') {
      const strVal = String(current ?? prop.default ?? '')
      return (
        <div key={key} className="space-y-1.5">
          <label className="block text-xs font-semibold text-slate-700">{label}</label>
          <select
            value={strVal}
            onChange={(e) => setVal(e.target.value)}
            className={inputCls}
          >
            {key === 'via_device_id' ? (
              <option value="server">server（服务端直接发包）</option>
            ) : (
              <option value="">自动选择首个在线音箱</option>
            )}
            {devices.map((d) => (
              <option key={d.device_id} value={d.device_id}>
                {d.name} ({d.device_id})
              </option>
            ))}
          </select>
          {prop.description && <p className="text-[11px] text-slate-500">{prop.description}</p>}
        </div>
      )
    }

    if (prop.type === 'integer' || prop.type === 'number') {
      return (
        <div key={key} className="space-y-1.5">
          <label className="block text-xs font-semibold text-slate-700">{label}</label>
          <input
            type="number"
            value={
              current !== undefined && current !== null
                ? Number(current)
                : Number(prop.default ?? 0)
            }
            onChange={(e) => setVal(e.target.value === '' ? 0 : Number(e.target.value))}
            className={inputCls}
          />
          {prop.description && <p className="text-[11px] text-slate-500">{prop.description}</p>}
        </div>
      )
    }

    if (prop.type === 'array' && prop.items?.type === 'string') {
      const arr = Array.isArray(current) ? current.map(String) : []
      return (
        <div key={key} className="space-y-1.5">
          <label className="block text-xs font-semibold text-slate-700">{label}</label>
          <input
            type="text"
            value={arr.join(', ')}
            placeholder={prop.description || '多个值用逗号分隔'}
            onChange={(e) => {
              const items = e.target.value
                .split(/[,，]/)
                .map((s) => s.trim())
                .filter(Boolean)
              setVal(items)
            }}
            className={inputCls}
          />
          {prop.description && <p className="text-[11px] text-slate-500">{prop.description}</p>}
        </div>
      )
    }

    return (
      <div key={key} className="space-y-1.5">
        <label className="block text-xs font-semibold text-slate-700">{label}</label>
        <input
          type="text"
          value={String(current ?? prop.default ?? '')}
          placeholder={prop.description || ''}
          onChange={(e) => setVal(e.target.value)}
          className={inputCls}
        />
        {prop.description && <p className="text-[11px] text-slate-500">{prop.description}</p>}
      </div>
    )
  }

  return (
    <div className="space-y-4">
      {entries.map(([key, prop]) => {
        if (prop.type === 'array' && prop.items?.type === 'object' && prop.items.properties) {
          const rows = Array.isArray(value[key])
            ? (value[key] as Record<string, unknown>[])
            : []
          const itemProps = prop.items.properties

          const addRow = () => {
            const fresh = defaultForSchema(prop.items!) as Record<string, unknown>
            updateKey(key, [...rows, fresh])
          }

          const updateRow = (idx: number, subKey: string, subVal: unknown) => {
            const copy = rows.map((r, i) => (i === idx ? { ...r, [subKey]: subVal } : r))
            updateKey(key, copy)
          }

          const removeRow = (idx: number) => {
            updateKey(
              key,
              rows.filter((_, i) => i !== idx),
            )
          }

          return (
            <div key={key} className="space-y-2.5">
              <div className="flex items-center justify-between">
                <div>
                  <div className="text-sm font-semibold text-slate-800">{prop.title || key}</div>
                  {prop.description && (
                    <div className="text-xs text-slate-500">{prop.description}</div>
                  )}
                </div>
                <button
                  type="button"
                  onClick={addRow}
                  className="px-3.5 py-1.5 rounded-xl bg-indigo-50 hover:bg-indigo-100 text-indigo-600 text-xs font-semibold transition cursor-pointer"
                >
                  + 添加一条
                </button>
              </div>

              {rows.length === 0 ? (
                <div className="rounded-xl border border-dashed border-slate-200 bg-slate-50/70 p-5 text-center text-xs text-slate-500">
                  暂无配置项，点击右上角「+ 添加一条」开始配置
                </div>
              ) : (
                <div className="space-y-3">
                  {rows.map((row, idx) => (
                    <div
                      key={idx}
                      className="rounded-2xl border border-slate-200 bg-slate-50/60 p-4 space-y-3"
                    >
                      <div className="flex items-center justify-between border-b border-slate-200/80 pb-2">
                        <span className="text-xs font-semibold text-indigo-600">
                          #{idx + 1} {String(row.name ?? row.id ?? '')}
                        </span>
                        <button
                          type="button"
                          onClick={() => removeRow(idx)}
                          className="text-xs font-medium text-rose-500 hover:text-rose-600 cursor-pointer"
                        >
                          删除
                        </button>
                      </div>
                      <div className="space-y-3">
                        {Object.entries(itemProps).map(([subKey, subProp]) =>
                          renderScalarField(subKey, subProp, row[subKey], (v) =>
                            updateRow(idx, subKey, v),
                          ),
                        )}
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )
        }

        return renderScalarField(key, prop, value[key], (v) => updateKey(key, v))
      })}
    </div>
  )
}
