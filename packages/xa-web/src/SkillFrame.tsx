import { useEffect, useRef, useState, type ComponentProps } from 'react'

/** Keep the navigating document hidden until its theme has been painted. */
export default function SkillFrame({ onLoad, style, ...props }: ComponentProps<'iframe'>) {
  const [ready, setReady] = useState(false)
  const pendingFrame = useRef(0)

  useEffect(() => () => cancelAnimationFrame(pendingFrame.current), [])

  return (
    <iframe
      {...props}
      style={{ ...style, visibility: ready ? 'visible' : 'hidden' }}
      onLoad={(event) => {
        const frame = event.currentTarget
        const theme = document.documentElement.dataset.theme
        // Built-in panels share the console origin. Apply synchronously so even
        // older installed panels cannot show their default light canvas first.
        try {
          const root = frame.contentDocument?.documentElement
          if (root && (theme === 'light' || theme === 'dark')) {
            root.dataset.theme = theme
            root.style.colorScheme = theme
          }
        } catch { /* External panels receive the existing context message. */ }
        onLoad?.(event)
        cancelAnimationFrame(pendingFrame.current)
        // Allow the child to process context and paint before exposing it.
        pendingFrame.current = requestAnimationFrame(() => {
          pendingFrame.current = requestAnimationFrame(() => setReady(true))
        })
      }}
    />
  )
}
