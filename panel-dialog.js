// Shared confirmation and short text editor for embedded skill panels.
function panelDialog({ title, message, action, value, danger = false }) {
  const dialog = document.createElement('dialog')
  dialog.className = 'panel-dialog'
  dialog.setAttribute('aria-labelledby', 'panel-dialog-title')
  dialog.innerHTML = `
    <form method="dialog">
      <header><h3 id="panel-dialog-title"></h3>
        <button type="button" class="secondary" aria-label="关闭对话框">✕</button>
      </header>
      <p id="panel-dialog-message"></p>
      <div class="xa-actions">
        <button type="button" class="secondary">取消</button>
        <button type="submit" value="accept"></button>
      </div>
    </form>`
  dialog.querySelector('h3').textContent = title
  const description = dialog.querySelector('p')
  description.textContent = message
  const submit = dialog.querySelector('[type=submit]')
  submit.textContent = action
  if (danger) submit.className = 'danger'
  for (const button of dialog.querySelectorAll('[type=button]')) {
    button.onclick = () => dialog.close()
  }
  const input = document.createElement('input')
  if (value !== undefined) {
    input.value = value
    input.setAttribute('aria-labelledby', description.id)
    input.autofocus = true
    description.after(input)
  }
  document.querySelector('.panel').append(dialog)
  return new Promise(resolve => {
    dialog.onclose = () => {
      dialog.remove()
      resolve(dialog.returnValue === 'accept' ? input.value : null)
    }
    dialog.showModal()
  })
}

async function confirmRemoval(kind, name) {
  const result = await panelDialog({
    title: '删除' + kind,
    message: '确定删除' + kind + '「' + name + '」吗？',
    action: '删除',
    danger: true,
  })
  return result !== null
}
