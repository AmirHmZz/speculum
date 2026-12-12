import { useState, type ReactNode } from 'react'
import { LogOut, Moon, Sun, type LucideIcon } from 'lucide-react'
import { BrandIcon } from './brand-icon'
import { Button } from './ui/button'

export function DashboardShell<View extends string>({
  home,
  username,
  role,
  pages,
  view,
  onNavigate,
  onLogout,
  children,
}: {
  home: '/admin' | '/account'
  username: string
  role: string
  pages: Record<View, { label: string; icon: LucideIcon }>
  view: View
  onNavigate: (view: View) => void
  onLogout: () => void
  children: ReactNode
}) {
  const [dark, setDark] = useState(() => document.documentElement.classList.contains('dark'))
  const themeLabel = dark ? 'Use light theme' : 'Use dark theme'

  function toggleTheme() {
    document.documentElement.classList.toggle('dark', !dark)
    setDark(!dark)
    try {
      localStorage.setItem('theme', dark ? 'light' : 'dark')
    } catch {
      // Keep the selection for this page when storage is unavailable.
    }
  }

  return (
    <>
      <header className="masthead">
        <div className="topbar">
          <a className="brand" href={home} aria-label="Speculum home">
            <span className="brand-icon"><BrandIcon size={22} /></span>
            speculum
          </a>
          <nav aria-label="Dashboard">
            {(Object.keys(pages) as View[]).map((key) => {
              const { label, icon: Icon } = pages[key]
              return (
                <button
                  key={key}
                  className="nav-item"
                  aria-current={view === key ? 'page' : undefined}
                  onClick={() => {
                    onNavigate(key)
                    window.scrollTo(0, 0)
                  }}
                >
                  <Icon size={17} aria-hidden="true" />
                  {label}
                </button>
              )
            })}
          </nav>
          <div className="profile">
            <Button variant="ghost" size="icon" aria-label={themeLabel} title={themeLabel} onClick={toggleTheme}>
              {dark ? <Sun /> : <Moon />}
            </Button>
            <span className="avatar" title={username}>{username.slice(0, 1).toUpperCase()}</span>
            <span className="profile-details">
              <strong title={username}>{username}</strong>
              <small>{role}</small>
            </span>
            <Button variant="ghost" size="icon" aria-label="Sign out" title="Sign out" onClick={onLogout}>
              <LogOut />
            </Button>
          </div>
        </div>
      </header>
      <main className="content">{children}</main>
    </>
  )
}
