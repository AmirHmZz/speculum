import { useEffect, useState, type FormEvent } from 'react'
import { Check, LockKeyhole, RefreshCw, Save } from 'lucide-react'
import {
  api,
  registries,
  put,
  type Registry,
  type RegistryConfig,
  type Settings,
  type DashboardSession,
  type ProxyConfig,
} from '../api'
import { Button } from '../components/ui/button'
import { NumberField } from '../components/number-field'
import { RegistrySelect } from '../components/registry-select'
import { Input } from '../components/ui/input'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '../components/ui/card'
import { PasswordForm } from '../auth-ui'
import { ErrorMessage, Field, Loading, Toggle, useData } from '../common'

const defaultProxy = { url: 'socks5h://127.0.0.1:1080', username: null, password: null }

const scanMessages = {
  idle: '',
  queued: 'OSV scan queued.',
  running: 'Checking cached packages with OSV…',
  completed: 'OSV scan complete.',
  incomplete: 'Some OSV checks could not complete. See the server logs for details.',
  failed: 'OSV scan failed. See the server logs for details.',
}
type ScanStatus = keyof typeof scanMessages

function OsvScanControl() {
  const [status, setStatus] = useState<ScanStatus>()
  const [starting, setStarting] = useState(false)
  const [error, setError] = useState('')
  const scanning = status === 'queued' || status === 'running'

  useEffect(() => {
    if (starting) return
    const controller = new AbortController()
    let timer: ReturnType<typeof setTimeout>
    async function readStatus() {
      try {
        const next = await api<ScanStatus>('/osv/scan', { signal: controller.signal })
        if (controller.signal.aborted) return
        setStatus(next)
        if (next === 'queued' || next === 'running') timer = setTimeout(readStatus, 1500)
      } catch (error) {
        if (controller.signal.aborted) return
        setStatus(undefined)
        setError((error as Error).message)
      }
    }
    void readStatus()
    return () => {
      controller.abort()
      clearTimeout(timer)
    }
  }, [starting])

  async function checkNow() {
    setStarting(true)
    setError('')
    try {
      setStatus(await api<ScanStatus>('/osv/scan', { method: 'POST' }))
    } catch (error) {
      setError((error as Error).message)
    } finally {
      setStarting(false)
    }
  }

  return (
    <div className="form">
      <div className="flex flex-wrap items-center gap-3">
        <Button type="button" variant="outline" disabled={starting || scanning} onClick={checkNow}>
          <RefreshCw className={starting || scanning ? 'animate-spin' : undefined} />
          Check now
        </Button>
        <p className="field-hint">Scan cached packages using the saved settings.</p>
      </div>
      {status && scanMessages[status] && <p className="field-hint" role="status">{scanMessages[status]}</p>}
      <ErrorMessage message={error} />
    </div>
  )
}

function ProxyFields({ proxy, onChange }: { proxy: ProxyConfig; onChange: (proxy: ProxyConfig) => void }) {
  return (
    <div className="proxy-form">
      <Field label="Proxy URL" hint="socks5h resolves DNS at the proxy. socks5 uses local DNS.">
        <Input required value={proxy.url}
          onChange={(e) => onChange({ ...proxy, url: e.target.value })}
          placeholder="socks5h://proxy.example.com:1080" />
      </Field>
      <div className="two-columns">
        <Field label="Proxy username (optional)">
          <Input value={proxy.username || ''} autoComplete="off"
            onChange={(e) => onChange({ ...proxy, username: e.target.value || null })} />
        </Field>
        <Field label="Proxy password (optional)" hint="A masked value preserves the current secret.">
          <Input type="password" autoComplete="new-password" value={proxy.password || ''}
            onChange={(e) => onChange({ ...proxy, password: e.target.value || null })} />
        </Field>
      </div>
    </div>
  )
}
export function SettingsPage({
  onCredentialsChanged,
}: {
  onCredentialsChanged: (session: DashboardSession) => void
}) {
  const resource = useData<Settings>('/settings')
  const [settings, setSettings] = useState<Settings>()
  const [proxyText, setProxyText] = useState('')
  const [tab, setTab] = useState<Registry>('pypi')
  const [error, setError] = useState('')
  const [saved, setSaved] = useState(false)
  const [busy, setBusy] = useState(false)
  useEffect(() => {
    if (resource.data) {
      setSettings(resource.data)
      setProxyText(resource.data.trusted_login_proxies.join(', '))
    }
  }, [resource.data])
  function update<Key extends keyof Settings>(key: Key, value: Settings[Key]) {
    setSettings((previous) => (previous ? { ...previous, [key]: value } : previous))
    setSaved(false)
  }
  function registry<Key extends keyof RegistryConfig>(key: Key, value: RegistryConfig[Key]) {
    if (settings)
      update('registries', {
        ...settings.registries,
        [tab]: { ...settings.registries[tab], [key]: value },
      })
  }
  async function save(event: FormEvent) {
    event.preventDefault()
    if (!settings) return
    setBusy(true)
    setError('')
    let persisted = false
    try {
      const payload = {
        ...settings,
        trusted_login_proxies: proxyText.split(',').map((entry) => entry.trim()).filter(Boolean),
        registries: Object.fromEntries(
          registries.map((kind) => [
            kind,
            {
              ...settings.registries[kind],
              allowed_artifact_hosts:
                settings.registries[kind].allowed_artifact_hosts.filter(Boolean),
              release_age_exceptions:
                settings.registries[kind].release_age_exceptions.map((entry) => entry.trim()).filter(Boolean),
            },
          ]),
        ),
      }
      await api('/settings', put(payload))
      persisted = true
      const refreshed = await api<Settings>('/settings')
      setSettings(refreshed)
      setProxyText(refreshed.trusted_login_proxies.join(', '))
      setSaved(true)
    } catch (error) {
      const message = (error as Error).message
      setError(persisted
        ? `Settings saved, but the dashboard could not reload them. ${message}`
        : message)
    } finally {
      setBusy(false)
    }
  }
  if (!settings) return resource.loading ? <Loading /> : <ErrorMessage message={resource.error} />
  const config = settings.registries[tab]
  return (
    <>
      <form onSubmit={save}>
        <div className="page-heading">
          <div>
            <h1>Settings</h1>
            <p>Changes apply immediately and are preserved across restarts.</p>
          </div>
          <Button disabled={busy}>
            {saved ? <Check /> : <Save />}
            {busy ? 'Saving…' : saved ? 'Saved' : 'Save changes'}
          </Button>
        </div>
        <ErrorMessage message={error || resource.error} />
        {saved && (
          <div role="status" className="notice success">
            <Check size={16} />
            Settings saved.
          </div>
        )}
        <fieldset disabled={busy} className="m-0 min-w-0 border-0 p-0">
        <Card className="settings-card">
          <CardHeader>
            <CardTitle>Public address</CardTitle>
            <CardDescription>
              The address clients use, including HTTPS when TLS is terminated by your reverse proxy.
            </CardDescription>
          </CardHeader>
          <CardContent>
            <Field
              label="Public base URL"
              hint="Use an origin without a path, e.g. https://mirror.example.com."
            >
              <Input
                type="url"
                required
                value={settings.public_base_url}
                onChange={(e) => update('public_base_url', e.target.value)}
              />
            </Field>
          </CardContent>
        </Card>
        <Card className="settings-card">
          <CardHeader className="settings-registry-heading">
            <div>
              <CardTitle>Registry settings</CardTitle>
              <CardDescription>Configure access, package age, upstream connectivity, and cache retention.</CardDescription>
            </div>
            <RegistrySelect value={tab} onValueChange={(kind) => setTab(kind as Registry)} allowAll={false} />
          </CardHeader>
          <CardContent className="form">
            <Toggle
              label="Registry enabled"
              hint="Accept metadata and download requests for this registry."
              checked={config.enabled}
              onChange={(value) => registry('enabled', value)}
            />
            <Toggle
              label="Require mirror authentication"
              hint="Allow access only to enabled mirror users with a valid token."
              checked={config.auth_required}
              onChange={(value) => registry('auth_required', value)}
            />
            <div className="form-divider" />
            <Field label="Upstream URL">
              <Input
                type="url"
                required
                value={config.upstream_url}
                onChange={(e) => registry('upstream_url', e.target.value)}
              />
            </Field>
            <Field
              label="Allowed artifact hosts"
              hint="Comma-separated hostnames. The upstream hostname is always allowed."
            >
              <Input
                value={config.allowed_artifact_hosts.join(', ')}
                onChange={(e) =>
                  registry(
                    'allowed_artifact_hosts',
                    e.target.value.split(',').map((s) => s.trim()),
                  )
                }
              />
            </Field>
            <div className="two-columns">
              <NumberField
                label="Artifact cache lifetime (seconds)"
                hint="Blank means forever. Changes recalculate expiry for files still stored."
                min={1}
                placeholder="Forever"
                value={config.cache_lifetime_seconds}
                onValueChange={(value) => registry('cache_lifetime_seconds', value)}
              />
              <NumberField
                label="Metadata freshness (seconds)"
                hint="Retained metadata can be used when upstream is unavailable."
                required
                min={0}
                value={config.metadata_freshness_seconds}
                onValueChange={(value) => registry('metadata_freshness_seconds', value ?? 0)}
              />
            </div>
            <div className="form-divider" />
            <NumberField
              label="Minimum release age (days)"
              hint="Defaults to 7 days. Set 0 to disable the release hold for this registry."
              min={0}
              max={3650}
              required
              value={config.minimum_release_age_days}
              onValueChange={(value) => registry('minimum_release_age_days', value ?? 0)}
            />
            <Field
              label="Release age exceptions"
              hint={tab === 'alpine' || tab.startsWith('debian') || tab.startsWith('ubuntu')
                ? 'Comma-separated repository package paths. Malware blocks still apply.'
                : 'Comma-separated exact package@version entries. Malware blocks still apply.'}
            >
              <Input
                value={config.release_age_exceptions.join(',')}
                onChange={(e) => registry('release_age_exceptions', e.target.value.split(','))}
              />
            </Field>
            <div className="form-divider" />
            <Toggle
              label="Use an upstream proxy"
              hint="Route metadata, artifacts, and audit requests through this proxy."
              checked={!!config.proxy}
              onChange={(value) =>
                registry(
                  'proxy',
                  value
                    ? defaultProxy
                    : null,
                )
              }
            />
            {config.proxy && (
              <ProxyFields proxy={config.proxy} onChange={(value) => registry('proxy', value)} />
            )}
          </CardContent>
        </Card>
        <Card className="settings-card">
          <CardHeader>
            <CardTitle>Package security</CardTitle>
            <CardDescription>Configure OSV checks for cached versions and downloads.</CardDescription>
          </CardHeader>
          <CardContent className="form">
            <NumberField
              label="OSV scan interval (seconds)"
              hint="The default is 86400 seconds (24 hours). Set 0 to disable periodic scans."
              required
              min={0}
              max={4294967295}
              value={settings.osv_scan_interval_seconds}
              onValueChange={(value) => update('osv_scan_interval_seconds', value ?? 0)}
            />
            <OsvScanControl />
            <Toggle
              label="Use a dedicated OSV proxy"
              hint="Applies to all OSV queries. When off, each query uses its registry’s connection settings."
              checked={!!settings.osv_proxy}
              onChange={(enabled) => update('osv_proxy', enabled ? defaultProxy : null)}
            />
            {settings.osv_proxy && (
              <ProxyFields proxy={settings.osv_proxy} onChange={(value) => update('osv_proxy', value)} />
            )}
          </CardContent>
        </Card>
        <Card className="settings-card">
          <CardHeader>
            <CardTitle>Service behavior</CardTitle>
            <CardDescription>Listener IP and port are configured at startup.</CardDescription>
          </CardHeader>
          <CardContent className="two-columns">
            <Field
              label="Trusted login proxies"
              hint="Comma-separated proxy IP addresses or CIDR ranges. Leave empty to use the direct connection address."
            >
              <Input
                value={proxyText}
                onChange={(event) => {
                  setProxyText(event.target.value)
                  setSaved(false)
                }}
              />
            </Field>
            {(
              [
                ['connect_timeout_seconds', 'Connection timeout (seconds)', 1],
                ['download_timeout_seconds', 'Download timeout (seconds)', 1],
                ['download_concurrency', 'Concurrent downloads', 1],
                ['cleanup_interval_seconds', 'Cleanup interval (seconds)', 1],
                ['admin_session_lifetime_seconds', 'Admin session lifetime (seconds)', 60],
                ['user_session_lifetime_seconds', 'User session lifetime (seconds)', 60],
              ] as const
            ).map(([key, label, min]) => (
              <NumberField
                key={key}
                label={label}
                required
                min={min}
                max={
                  key === 'download_concurrency'
                    ? 256
                    : key === 'admin_session_lifetime_seconds' ||
                        key === 'user_session_lifetime_seconds'
                      ? 2592000
                      : undefined
                }
                value={settings[key]}
                onValueChange={(value) => update(key, value ?? min)}
              />
            ))}
          </CardContent>
        </Card>
        </fieldset>
      </form>
      <Card className="settings-card">
        <CardHeader>
          <CardTitle>
            <span className="flex items-center gap-2">
              <LockKeyhole size={16} />
              Admin account
            </span>
          </CardTitle>
          <CardDescription>
            The administrator username is admin. Password changes sign out other admin sessions.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <PasswordForm role="admin" onChanged={onCredentialsChanged} />
        </CardContent>
      </Card>
    </>
  )
}
