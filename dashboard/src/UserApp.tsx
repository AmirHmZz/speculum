import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from './components/ui/table'
import { useEffect, useState, type FormEvent } from 'react'
import {
  KeyRound,
  LayoutDashboard,
  Plus,
  Trash2,
  UserRound,
  Package,
} from 'lucide-react'
import {
  userApi,
  post,
  setCsrf,
  type DashboardSession,
  type UserToken,
  type Registry,
} from './api'
import { Login, PasswordForm, PasswordGate } from './auth-ui'
import { DashboardShell } from './components/dashboard-shell'
import { Button } from './components/ui/button'
import { Input } from './components/ui/input'
import { Card, CardContent, CardHeader, CardTitle, CardDescription } from './components/ui/card'
import { Dialog } from './components/ui/dialog'
import {
  Code,
  ConfirmProvider,
  ErrorMessage,
  Field,
  Loading,
  useConfirm,
  useData,
} from './common'
import { date } from './lib/utils'
import { Overview } from './pages/Overview'
import { Packages } from './pages/Packages'

type View = 'overview' | 'packages' | 'tokens' | 'account'
const pages = {
  overview: { label: 'Overview', icon: LayoutDashboard },
  packages: { label: 'Packages', icon: Package },
  tokens: { label: 'Tokens', icon: KeyRound },
  account: { label: 'Account', icon: UserRound },
}
export function UserApp() {
  const [session, setSession] = useState<DashboardSession | null>(null)
  const [checking, setChecking] = useState(true)
  const [view, setView] = useState<View>('overview')
  const [packageRegistry, setPackageRegistry] = useState<Registry | ''>('')
  const [error, setError] = useState('')
  function acceptSession(session: DashboardSession) {
    setSession(session)
    setCsrf(session.csrf_token, 'user')
  }
  useEffect(() => {
    userApi<DashboardSession>('/session')
      .then(acceptSession)
      .catch(() => {})
      .finally(() => setChecking(false))
    const expire = () => {
      setSession(null)
      setCsrf('', 'user')
    }
    window.addEventListener('user-session-expired', expire)
    return () => window.removeEventListener('user-session-expired', expire)
  }, [])
  async function logout() {
    await userApi('/session', { method: 'DELETE' })
    setSession(null)
    setCsrf('', 'user')
  }
  if (checking) return <Loading />
  if (!session) return <Login />
  if (session.must_change_password)
    return <PasswordGate role="user" onChanged={acceptSession} onLogout={logout} />
  return (
    <ConfirmProvider>
      <DashboardShell
        home="/account"
        username={session.username}
        role="Mirror user"
        pages={pages}
        view={view}
        onNavigate={(page) => {
          setPackageRegistry('')
          setView(page)
        }}
        onLogout={() => logout().catch((error: Error) => setError(error.message))}
      >
        <ErrorMessage message={error} />
        {view === 'overview' && <Overview role="user" username={session.username} onPackages={(registry) => {
            setPackageRegistry(registry ?? '')
            setView('packages')
            window.scrollTo(0, 0)
          }} />}
        {view === 'packages' && <Packages role="user" key={packageRegistry} initialRegistry={packageRegistry} />}
        {view === 'tokens' && <UserTokens />}
        {view === 'account' && (
          <>
            <div className="page-heading">
              <div>
                <h1>Account</h1>
                <p>Signed in as {session.username}.</p>
              </div>
            </div>
            <Card className="settings-card">
              <CardHeader>
                <CardTitle>Change password</CardTitle>
                <CardDescription>
                  This changes dashboard access. Your package tokens stay valid.
                </CardDescription>
              </CardHeader>
              <CardContent>
                <PasswordForm role="user" onChanged={acceptSession} />
              </CardContent>
            </Card>
          </>
        )}
      </DashboardShell>
    </ConfirmProvider>
  )
}
function UserTokens() {
  const [revision, setRevision] = useState(0)
  const data = useData<UserToken[]>(
    '/tokens',
    revision,
    'user',
  )
  const [open, setOpen] = useState(false)
  const [name, setName] = useState('')
  const [issued, setIssued] = useState('')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const confirm = useConfirm()
  async function create(event: FormEvent) {
    event.preventDefault()
    setBusy(true)
    setError('')
    try {
      const result = await userApi<{ token: string }>('/tokens', post({ name }))
      setIssued(result.token)
      setRevision(revision + 1)
    } catch (error) {
      setError((error as Error).message)
    } finally {
      setBusy(false)
    }
  }
  return (
    <>
      <div className="page-heading">
        <div>
          <h1>Tokens</h1>
          <p>Issue a named token for each client. Tokens work across protected registries.</p>
        </div>
        <Button
          onClick={() => {
            setOpen(true)
            setIssued('')
            setName('')
            setError('')
          }}
        >
          <Plus />
          New token
        </Button>
      </div>
      <ErrorMessage message={data.error} />
      <Card>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Name</TableHead>
              <TableHead>Prefix</TableHead>
              <TableHead>Created</TableHead>
              <TableHead>Last used</TableHead>
              <TableHead>Actions</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {data.data?.map((token) => (
              <TableRow key={token.id}>
                <TableCell>
                  <span className="flex items-center gap-2">
                    <KeyRound size={16} />
                    {token.name}
                  </span>
                </TableCell>
                <TableCell className="font-mono whitespace-nowrap">{token.prefix}…</TableCell>
                <TableCell className="muted text-xs">{date(token.created_at)}</TableCell>
                <TableCell className="muted text-xs whitespace-nowrap">
                  {token.last_used_at === null ? 'Never' : date(token.last_used_at)}
                </TableCell>
                <TableCell>
                  <Button
                    variant="ghost"
                    size="icon"
                    aria-label={`Revoke ${token.name}`}
                    onClick={() =>
                      confirm({
                        title: 'Revoke token?',
                        description: `${token.name} will immediately stop working.`,
                        action: async () => {
                          await userApi(`/tokens/${token.id}`, { method: 'DELETE' })
                          setRevision(revision + 1)
                        },
                      })
                    }
                  >
                    <Trash2 />
                  </Button>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
        {data.loading && !data.data && <Loading />}
        {data.data?.length === 0 && (
          <div className="empty">
            <KeyRound size={30} />
            <h3>No tokens yet</h3>
            <p>Create a token to connect your package managers.</p>
          </div>
        )}
      </Card>
      <Dialog
        open={open}
        onOpenChange={(open) => {
          if (!busy) {
            setOpen(open)
            if (!open) setIssued('')
          }
        }}
        title={issued ? 'Token created' : 'Create token'}
        description={
          issued
            ? 'Copy this token now. It cannot be displayed again.'
            : 'Use the token as the password for Python, Go, APT, or APK clients, or as the registry token for JavaScript and Cargo clients.'
        }
      >
        {issued ? (
          <>
            <Code>{issued}</Code>
            <Button
              onClick={() => {
                setOpen(false)
                setIssued('')
              }}
            >
              Done
            </Button>
          </>
        ) : (
          <form className="form" onSubmit={create}>
            <ErrorMessage message={error} />
            <Field label="Token name">
              <Input
                value={name}
                required
                maxLength={100}
                placeholder="e.g. My laptop"
                onChange={(e) => setName(e.target.value)}
              />
            </Field>
            <Button disabled={busy}>{busy ? 'Creating…' : 'Create token'}</Button>
          </form>
        )}
      </Dialog>
    </>
  )
}
