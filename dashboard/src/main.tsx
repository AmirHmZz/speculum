import React from 'react'
import ReactDOM from 'react-dom/client'
import App from './App'
import './style.css'

try {
  document.documentElement.classList.toggle('dark', localStorage.getItem('theme') === 'dark')
} catch {
  // Browsers can block storage. The dashboard can still use its default palette.
}

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
)
