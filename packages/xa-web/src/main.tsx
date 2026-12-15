import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import './index.css'
import App from './App'
import { installDemoMock } from './demoMock'

if (import.meta.env.VITE_DEMO_MODE === 'true') {
  installDemoMock()
}

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <App />
  </StrictMode>,
)
