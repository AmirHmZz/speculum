import { useState } from 'react'
import {
  Activity, ArrowDownToLine, ArrowRight, Gauge, HardDrive, KeyRound, Package,
  RefreshCw, Terminal,
} from 'lucide-react'
import {
  isDistro, labels, registries, registryIcon, registryDescription,
  type ClientConfig, type DashboardRole, type ProxyConfig, type Registry, type Summary, type Totals,
} from '../api'
import { Button } from '../components/ui/button'
import { Card } from '../components/ui/card'
import { ErrorMessage, Loading, Stat, useData } from '../common'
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
  const summary = useData<Summary>('/summary', revision, role)
  const settings = useData<OverviewConfig>(role === 'admin' ? '/settings' : '/config', revision, role)
  if (!summary.data) return summary.loading ? <Loading /> : <ErrorMessage message={summary.error} />
  const { total, registries: registryStats } = summary.data
  const refreshing = summary.loading || settings.loading
  const visible = registries.filter((kind) => scope === 'all' || (scope === 'distro') === isDistro(kind))

  return (
    <div className="overview">
      <div className="page-heading overview-heading">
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
      <div className="stats-grid">
        <Stat label="Cached packages" value={number(total.packages)} detail={`${number(total.versions)} versions downloaded`} icon={<Package size={17} />} />
        <Stat label="Cache storage" value={bytes(total.stored_bytes)} detail={`${number(total.files)} files on disk`} icon={<HardDrive size={17} />} />
        <Stat label="Download requests" value={number(total.requests)} detail={`${number(total.hits)} served from cache`} icon={<ArrowDownToLine size={17} />} />
        <Stat label="Cache hit rate" value={total.requests ? `${Math.round(total.hits / total.requests * 100)}%` : '—'} detail={total.requests ? `${number(total.misses)} cache misses` : 'No downloads yet'} icon={<Gauge size={17} />} />
      </div>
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
              const stats = registryStats[kind]
              const config = settings.data?.registries[kind]
              return (
                <li key={kind}>
                  <button className="mirror-row mirror-columns" onClick={() => onPackages(kind)} aria-label={`Browse ${labels[kind]} packages`}>
                    <span className="mirror-name">
                      <span className={`registry-logo ${kind}`} aria-hidden="true">{registryIcon(kind)}</span>
                      <span>
                        <strong>{labels[kind]}</strong>
                        <small>{registryDescription(kind)}</small>
                      </span>
                    </span>
                    <span className="mirror-status">
                      <span className={`mirror-state ${config?.enabled ? 'enabled' : ''}`}>
                        <span aria-hidden="true" />{config ? (config.enabled ? 'Enabled' : 'Disabled') : 'Unknown'}
                      </span>
                      {config?.enabled && (
                        <small>{config.auth_required && <KeyRound size={11} aria-hidden="true" />}{config.auth_required ? 'Token' : 'Public'}{role === 'admin' && config.proxy && ' · Proxy'}</small>
                      )}
                    </span>
                    <span className="mirror-count">{number(stats.packages)}</span>
                    <span className="mirror-storage">{bytes(stats.stored_bytes)}</span>
                    <span className="mirror-requests">{number(stats.requests)}</span>
                    <ArrowRight className="mirror-arrow" size={15} aria-hidden="true" />
                  </button>
                </li>
              )
            })}
          </ul>
        </Card>
        <div className="overview-rail">
          <Traffic total={total} />
          <Card className="connect-card">
            <span className="connect-icon"><Terminal size={21} /></span>
            <h2>Connect a package manager</h2>
            <p>Get the mirror URL and copy the configuration for your client.</p>
            <Button variant="outline" asChild>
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

function Traffic({ total }: { total: Totals }) {
  const hitPercent = total.requests ? Math.round(total.hits / total.requests * 100) : 0
  return (
    <section className="traffic-panel" aria-labelledby="traffic-title">
      <div className="traffic-title">
        <div>
          <h2 id="traffic-title">Download traffic</h2>
          <p>Lifetime totals</p>
        </div>
        <Activity size={19} aria-hidden="true" />
      </div>
      <div className="traffic-volume">
        <strong>{bytes(total.client_bytes)}</strong>
        <span>delivered to clients</span>
      </div>
      <div className={`traffic-meter ${total.requests ? 'has-traffic' : ''}`} aria-hidden="true">
        <span style={{ width: `${hitPercent}%` }} />
      </div>
      <div className="traffic-key">
        <span><i aria-hidden="true" />{number(total.hits)} hits</span>
        <span><i aria-hidden="true" />{number(total.misses)} misses</span>
      </div>
      <dl className="traffic-details">
        <div><dt>Upstream downloads</dt><dd>{number(total.upstream_downloads)}</dd></div>
        <div><dt>Upstream traffic</dt><dd>{bytes(total.upstream_bytes)}</dd></div>
        <div><dt>Failed downloads</dt><dd>{number(total.failures)}</dd></div>
      </dl>
    </section>
  )
}
