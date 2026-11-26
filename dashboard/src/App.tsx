import { useEffect, useState } from 'react'
import {
  LayoutDashboard,
  Package,
  Settings2,
  Users,
} from 'lucide-react'
import { api, setCsrf, type DashboardSession, type Registry } from './api'
import { DashboardShell } from './components/dashboard-shell'
import { ConfirmProvider, ErrorMessage, Loading } from './common'
import { Overview } from './pages/Overview'
import { Packages } from './pages/Packages'
import { UsersPage } from './pages/Users'
import { SettingsPage } from './pages/Settings'
import { Login, PasswordGate } from './auth-ui'
import { UserApp } from './UserApp'

type View = 'overview' | 'packages' | 'users' | 'settings'
const pages = {
  overview: { label: 'Overview', icon: LayoutDashboard },
  packages: { label: 'Packages', icon: Package },
  users: { label: 'Mirror users', icon: Users },
  settings: { label: 'Settings', icon: Settings2 },
}
export default function App() {
  if (window.location.pathname.startsWith('/account')) return <UserApp />
  if (window.location.pathname.startsWith('/admin')) return <AdminApp />
  return <Login />
}
function AdminApp() {
  const [username, setUsername] = useState<string | null>(null)
  const [checking, setChecking] = useState(true)
  const [mustChange, setMustChange] = useState(false)
  function acceptSession(session: DashboardSession) {
    setUsername(session.username)
    setCsrf(session.csrf_token)
    setMustChange(session.must_change_password)
  }
  const [view, setView] = useState<View>('overview')
  const [packageRegistry, setPackageRegistry] = useState<Registry | ''>('')
  const [error, setError] = useState('')
  useEffect(() => {
    api<DashboardSession>('/session')
      .then(acceptSession)
      .catch(() => {})
      .finally(() => setChecking(false))
    const expire = () => {
      setUsername(null)
      setCsrf('')
    }
    window.addEventListener('admin-session-expired', expire)
    return () => window.removeEventListener('admin-session-expired', expire)
  }, [])
  async function logout() {
    await api('/session', { method: 'DELETE' })
    setUsername(null)
    setCsrf('')
  }
  if (checking) return <Loading />
  if (!username) return <Login />
  if (mustChange)
    return (
      <PasswordGate
        role="admin"
        onChanged={acceptSession}
        onLogout={logout}
      />
    )
  return (
    <ConfirmProvider>
      <DashboardShell
        home="/admin"
        username={username}
        role="Administrator"
        pages={pages}
        view={view}
        onNavigate={(page) => {
          setPackageRegistry('')
          setView(page)
        }}
        onLogout={() => logout().catch((error: Error) => setError(error.message))}
      >
        <ErrorMessage message={error} />
        {view === 'overview' && <Overview onPackages={(registry) => {
            setPackageRegistry(registry ?? '')
            setView('packages')
            window.scrollTo(0, 0)
          }} />}
        {view === 'packages' && <Packages key={packageRegistry} initialRegistry={packageRegistry} />}
        {view === 'users' && <UsersPage />}
        {view === 'settings' && <SettingsPage onCredentialsChanged={acceptSession} />}
      </DashboardShell>
    </ConfirmProvider>
  )
}
