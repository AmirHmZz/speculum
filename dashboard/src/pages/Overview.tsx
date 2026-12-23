import { useState } from 'react'
import {
  Activity, ArrowDownToLine, ArrowRight, ChevronRight, HardDrive, KeyRound, Package,
  RefreshCw, Send, Terminal,
} from 'lucide-react'
import {
  isDistro, labels, registries, registryIcon, registryDescription,
  type ClientConfig, type DashboardRole, type ProxyConfig, type Registry, type Summary, type Totals,
} from '../api'
import { Button } from '../components/ui/button'
import { Card } from '../components/ui/card'
import { ErrorMessage, Stat, useData } from '../common'
import { bytes, number } from '../lib/utils'
import { ClientConfiguration } from '../components/client-configuration'

interface OverviewConfig extends Omit<ClientConfig, 'registries'> {
  registries: Record<Registry, ClientConfig['registries'][Registry] & { proxy?: ProxyConfig | null }>
}

const scopes = { all: 'All', language: 'Languages', distro: 'Linux' } as const
type Scope = keyof typeof scopes

export function Overview({ onPackages, role = 'admin', username }: {
  onPackages: (registry?: Registry) => void
  role?: DashboardRole
  username?: string
}) {
  const [revision, setRevision] = useState(0)
  const [scope, setScope] = useState<Scope>('all')
  const summary = useData<Summary>(revision ? '/summary?refresh=true' : '/summary', revision, role)
  const settings = useData<OverviewConfig>(role === 'admin' ? '/settings' : '/config', revision, role)
  const total = summary.data?.total
  const hitPercent = total?.requests ? (total.hits / total.requests) * 100 : 0
  const loadingStats = summary.loading && !total
  const refreshing = summary.loading || settings.loading
  const visible = registries.filter((kind) => scope === 'all' || (scope === 'distro') === isDistro(kind))

  return (
    <div className="overview">
      <div className="page-heading">
        <div>
          <h1>Overview</h1>
          <p>Monitor package mirrors, cache storage, and download traffic.</p>
        </div>
        <div className="heading-actions">
          <Button variant="outline" disabled={refreshing} onClick={() => setRevision((value) => value + 1)}>
            <RefreshCw className={refreshing ? 'animate-spin' : undefined} />
            Refresh
          </Button>
          <Button onClick={() => onPackages()}>
            Browse packages <ArrowRight />
          </Button>
        </div>
      </div>
      <ErrorMessage message={summary.error || settings.error} />
      {loadingStats && <p className="sr-only" role="status">Loading dashboard statistics</p>}
      <Card className="stats-grid" aria-busy={loadingStats}>
        <Stat
          label="Cached packages"
          value={total ? number(total.packages) : '—'}
          detail={total && `${number(total.versions)} versions downloaded`}
          icon={<Package size={17} />}
        />
        <Stat
          label="Cache storage"
          value={total ? bytes(total.stored_bytes) : '—'}
          detail={total && `${number(total.files)} files on disk`}
          icon={<HardDrive size={17} />}
        />
        <Stat
          label="Download requests"
          value={total ? number(total.requests) : '—'}
          detail={total && (total.requests ? `${Math.round(hitPercent)}% served from cache` : 'No downloads yet')}
          icon={<ArrowDownToLine size={17} />}
        />
        <Stat
          label="Client traffic"
          value={total ? bytes(total.client_bytes) : '—'}
          detail={total && `${bytes(total.upstream_bytes)} from upstream`}
          icon={<Send size={17} />}
        />
      </Card>
      <div className="overview-grid">
        <Card className="mirror-panel">
          <div className="panel-heading">
            <div>
              <h2>Package mirrors</h2>
              <p className="muted">{settings.data
                ? `${registries.filter((kind) => settings.data?.registries[kind]?.enabled).length} of ${registries.length} enabled`
                : `${registries.length} supported mirrors`}</p>
            </div>
            <div className="mirror-scopes" role="group" aria-label="Filter package mirrors">
              {(Object.keys(scopes) as Scope[]).map((kind) => (
                <button key={kind} aria-pressed={scope === kind} onClick={() => setScope(kind)}>
                  {scopes[kind]}
                </button>
              ))}
            </div>
          </div>
          <div className="mirror-list-header mirror-columns" aria-hidden="true">
            <span>Mirror</span><span>Status</span><span>Cached</span><span>Storage</span><span>Requests</span><span />
          </div>
          <ul className="mirror-list">
            {visible.map((kind) => {
              const stats = summary.data?.registries[kind]
              const config = settings.data?.registries[kind]
              const share = stats && total?.stored_bytes ? (stats.stored_bytes / total.stored_bytes) * 100 : 0
              return (
                <li key={kind}>
                  <button
                    className="mirror-row mirror-columns"
                    onClick={() => onPackages(kind)}
                    aria-label={`Browse ${labels[kind]} packages`}
                    aria-describedby={`mirror-status-${kind} mirror-count-${kind} mirror-storage-${kind} mirror-requests-${kind}`}
                  >
                    <span className="mirror-name">
                      <span className={`registry-logo ${kind}`} aria-hidden="true">{registryIcon(kind)}</span>
                      <span>
                        <strong>{labels[kind]}</strong>
                        <small>{registryDescription(kind)}</small>
                      </span>
                    </span>
                    <span className="mirror-status" id={`mirror-status-${kind}`}>
                      <span className={`mirror-state ${config?.enabled ? 'enabled' : ''}`}>
                        <span aria-hidden="true" />{config ? (config.enabled ? 'Enabled' : 'Disabled') : 'Unknown'}
                      </span>
                      {config?.enabled && (
                        <small>{config.auth_required && <KeyRound size={11} aria-hidden="true" />}{config.auth_required ? 'Token' : 'Public'}{role === 'admin' && config.proxy && ' · Proxy'}</small>
                      )}
                    </span>
                    <span className="mirror-count" id={`mirror-count-${kind}`}>
                      <span className="metric-label">Cached</span> {stats ? number(stats.packages) : '—'}
                    </span>
                    <span className="mirror-storage" id={`mirror-storage-${kind}`} title={stats && `${share.toFixed(1)}% of cache storage`}>
                      <span className="metric-label">Storage</span>{' '}
                      {stats ? bytes(stats.stored_bytes) : '—'}
                      <span className="storage-track" aria-hidden="true">
                        <span style={{ width: `${share}%` }} />
                      </span>
                    </span>
                    <span className="mirror-requests" id={`mirror-requests-${kind}`}>
                      <span className="metric-label">Requests</span> {stats ? number(stats.requests) : '—'}
                    </span>
                    <ChevronRight className="mirror-arrow" size={15} aria-hidden="true" />
                  </button>
                </li>
              )
            })}
          </ul>
        </Card>
        <div className="overview-rail">
          <Traffic total={total} hitPercent={hitPercent} loading={loadingStats} />
          <Card className="connect-card">
            <span className="connect-icon"><Terminal size={21} /></span>
            <h2>Connect a package manager</h2>
            <p>Get the mirror URL and copy the configuration for your client.</p>
            <Button asChild>
              <a href="#client-setup">Client setup <ArrowRight /></a>
            </Button>
          </Card>
        </div>
      </div>
      <section id="client-setup" aria-label="Client configuration">
        <ClientConfiguration config={settings.data} username={username} />
      </section>
    </div>
  )
}

function Traffic({ total, hitPercent, loading }: { total?: Totals; hitPercent: number; loading: boolean }) {
  return (
    <section className="surface traffic-panel" aria-labelledby="traffic-title" aria-busy={loading}>
      <div className="traffic-title">
        <h2 id="traffic-title">Download traffic</h2>
        <Activity size={18} aria-hidden="true" />
      </div>
      <p className="muted">Lifetime totals</p>
      <div
        className="traffic-ring"
        style={total?.requests ? {
          background: `conic-gradient(var(--hit) ${hitPercent}%, var(--miss) 0)`,
        } : undefined}
      >
        <div>
          <strong>{total?.requests ? `${Math.round(hitPercent)}%` : '—'}</strong>
          <span>Cache hit rate</span>
        </div>
      </div>
      <dl className="traffic-key">
        <div><dt>Hits</dt><dd>{total ? number(total.hits) : '—'}</dd></div>
        <div><dt>Misses</dt><dd>{total ? number(total.misses) : '—'}</dd></div>
      </dl>
      <dl className="traffic-details">
        <div><dt>Upstream downloads</dt><dd>{total ? number(total.upstream_downloads) : '—'}</dd></div>
        <div><dt>Upstream traffic</dt><dd>{total ? bytes(total.upstream_bytes) : '—'}</dd></div>
        <div><dt>Failed downloads</dt><dd>{total ? number(total.failures) : '—'}</dd></div>
      </dl>
    </section>
  )
}
