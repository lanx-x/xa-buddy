import { useLayoutEffect, useRef, type ReactNode } from 'react'

type ModalProps = {
  size: 'device' | 'config' | 'install' | 'logs' | 'permissions'
  onDismiss: () => void
  onHostChange: (host: HTMLDialogElement | null) => void
  children: ReactNode
}

export default function Modal({ size, onDismiss, onHostChange, children }: ModalProps) {
  const ref = useRef<HTMLDialogElement>(null)
  useLayoutEffect(() => {
    const dialog = ref.current!
    dialog.showModal()
    onHostChange(dialog)
    return () => {
      dialog.close()
      onHostChange(null)
    }
  }, [onHostChange])

  return (
    <dialog
      ref={ref}
      aria-labelledby={`title-${size}`}
      className={`xa-dialog xa-dialog-${size}`}
      onCancel={(event) => {
        event.preventDefault()
        onDismiss()
      }}
    >
      <div className="xa-modal-pop">
        <button type="button" className="xa-close" aria-label="关闭对话框" onClick={onDismiss}>✕</button>
        {children}
      </div>
    </dialog>
  )
}
