import { useEffect, useState, type ReactNode } from 'react'
import { ChevronRight, LogOut, Moon, PanelTop, Sun, type LucideIcon } from 'lucide-react'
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
  const [dark, setDark] = useState(() => localStorage.getItem('theme') === 'dark')
  useEffect(() => {
    document.documentElement.classList.toggle('dark', dark)
    localStorage.setItem('theme', dark ? 'dark' : 'light')
  }, [dark])

  return (
    <div className="shell">
      <aside className="sidebar">
        <a className="brand" href={home} aria-label="Speculum home">
          <span className="brand-icon"><BrandIcon size={22} /></span>
          <span>speculum</span>
        </a>
        <nav aria-label="Dashboard">
          {(Object.keys(pages) as View[]).map((key) => {
            const { label, icon: Icon } = pages[key]
            return (
              <button
                key={key}
                className={`nav-item ${view === key ? 'active' : ''}`}
                aria-current={view === key ? 'page' : undefined}
                onClick={() => {
                  onNavigate(key)
                  window.scrollTo(0, 0)
                }}
              >
                <Icon size={18} aria-hidden="true" />
                <span>{label}</span>
              </button>
            )
          })}
        </nav>
        <div className="admin-profile">
          <span className="avatar" aria-hidden="true">{username.slice(0, 1).toUpperCase()}</span>
          <span className="profile-details">
            <strong title={username}>{username}</strong>
            <small>{role}</small>
          </span>
          <Button variant="ghost" size="icon" aria-label="Sign out" onClick={onLogout}>
            <LogOut />
          </Button>
        </div>
      </aside>
      <main className="main">
        <header className="topbar">
          <span className="breadcrumb">
            <PanelTop size={15} aria-hidden="true" />
            Dashboard <ChevronRight size={13} aria-hidden="true" />
            <strong>{pages[view].label}</strong>
          </span>
          <Button
            variant="outline"
            size="icon"
            aria-label={dark ? 'Use light theme' : 'Use dark theme'}
            onClick={() => setDark(!dark)}
          >
            {dark ? <Sun /> : <Moon />}
          </Button>
          <Button className="mobile-sign-out" variant="outline" size="icon" aria-label="Sign out" onClick={onLogout}>
            <LogOut />
          </Button>
        </header>
        <div className="content">{children}</div>
      </main>
    </div>
  )
}
