import { useState } from 'react'
import type { ClientConfig, Registry } from '../api'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from './ui/card'
import { Code } from '../common'
import { aptSources, aptCredentials, apkCredentials } from '../lib/distro-config'
const clients = [
  ['uv', 'Python · uv'],
  ['npm', 'JavaScript · npm'],
  ['bun', 'JavaScript · Bun'],
  ['deno', 'JavaScript · Deno'],
  ['cargo', 'Rust · Cargo'],
  ['go', 'Go'],
  ['debian', 'Debian · APT'],
  ['ubuntu', 'Ubuntu · APT'],
  ['ubuntu-ports', 'Ubuntu ports · APT'],
  ['alpine', 'Alpine · APK'],
] as const

export function ClientConfiguration({
  config,
  username,
}: {
  config?: ClientConfig
  username?: string
}) {
  const [client, setClient] = useState<(typeof clients)[number][0]>('uv')
  const base = config?.public_base_url.replace(/\/$/, '') || 'https://mirror.example.com'
  const npmrc = `registry=${base}/npm/\n${base.replace(/^https?:/, '')}/npm/:_authToken=\${SPECULUM_TOKEN}`
  const goAuth = config?.registries.go?.auth_required !== false
  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-lg">Client configuration</CardTitle>
        <CardDescription>
          Select your package manager for a configuration you can copy.
        </CardDescription>
      </CardHeader>
      <CardContent className="client-configs">
        <div className="client-picker" role="group" aria-label="Package manager">
          {clients.map(([key, label]) => (
            <button key={key} aria-pressed={client === key} onClick={() => setClient(key)}>
              {label}
            </button>
          ))}
        </div>
        <div className="client-snippet">
          {client === 'uv' && <div>
            <h3>Python · uv</h3>
            <Code>{`[[tool.uv.index]]\nname = "speculum"\nurl = "${base}/pypi/simple/"\ndefault = true\n\n# Set environment variables when authentication is enabled:\n# UV_INDEX_SPECULUM_USERNAME=${username || '<username>'}\n# UV_INDEX_SPECULUM_PASSWORD=<token>`}</Code>
          </div>}
          {client === 'npm' && <div>
            <h3>JavaScript · npm (.npmrc)</h3>
            <Code>{npmrc}</Code>
            <p className="muted">Set SPECULUM_TOKEN to your mirror token when authentication is required.</p>
          </div>}
          {client === 'bun' && <div>
            <h3>JavaScript · Bun (bunfig.toml)</h3>
            <Code>{`[install]\nregistry = { url = "${base}/npm/", token = "$SPECULUM_TOKEN" }`}</Code>
            <p className="muted">
              Run <code>bun install</code>. Bun also accepts the npm configuration above. For public
              access, use a plain registry URL without the token.
            </p>
          </div>}
          {client === 'deno' && <div>
            <h3>JavaScript · Deno (.npmrc)</h3>
            <Code>{npmrc}</Code>
            <p className="muted">Declare npm dependencies in deno.json:</p>
            <Code>{`{\n  "imports": {\n    "chalk": "npm:chalk@5"\n  }\n}`}</Code>
            <p className="muted">
              Run <code>deno install</code>. Only npm dependencies use this mirror; JSR and HTTP
              imports use their original sources. For public access, omit the auth token line.
            </p>
          </div>}
          {client === 'cargo' && <div>
            <h3>Rust · .cargo/config.toml</h3>
            <Code>{`[source.crates-io]\nreplace-with = "speculum"\n\n[registries.speculum]\nindex = "sparse+${base}/cargo/index/"\ncredential-provider = "cargo:token"\n\n# Set CARGO_REGISTRIES_SPECULUM_TOKEN=<token>`}</Code>
          </div>}
          {client === 'go' && <div>
            <h3>Go Modules</h3>
            <Code>{`go env -w GOPROXY=${base}/go/`}</Code>
            {goAuth && <>
              <p className="muted">Use an HTTPS mirror URL and save your mirror username and token in .netrc (_netrc on Windows). Go also supports a custom credential file through NETRC.</p>
              <Code>{`machine ${new URL(base).hostname}\nlogin ${username || '<username>'}\npassword <token>`}</Code>
            </>}
            <p className="muted">Go keeps checksum verification enabled. The mirror relays sum.golang.org requests when the upstream proxy supports them.</p>
          </div>}

          {(['debian', 'ubuntu', 'ubuntu-ports'] as const).filter((kind) => client === kind).map((kind) => {
            const distro = kind === 'debian' ? 'debian' : 'ubuntu'
            const kinds: Registry[] = kind === 'ubuntu-ports' ? [kind] : [distro, `${distro}-security`]
            const auth = aptCredentials(base, kinds, config, username)
            return (
              <div key={kind}>
                <h3>{kind === 'debian' ? 'Debian' : kind === 'ubuntu' ? 'Ubuntu · AMD64 / i386' : 'Ubuntu ports · ARM64 and other ports'} · APT</h3>
                <p className="muted">Save as /etc/apt/sources.list.d/speculum.sources. Replace &lt;release&gt; with your installed release codename and replace matching existing sources to avoid bypassing the mirror.</p>
                <Code>{aptSources(base, distro, kind === 'ubuntu-ports')}</Code>
                {auth ? <>
                  <p className="muted">Save credentials as /etc/apt/auth.conf.d/speculum.conf, owned by root with permissions 0600. Use a generated token as the password.</p>
                  <Code>{auth}</Code>
                </> : <p className="muted">Authentication is disabled for these mirrors; no credential file is needed.</p>}
              </div>
            )
          })}
          {client === 'alpine' && <div>
            <h3>Alpine · APK</h3>
            <p className="muted">Replace matching entries in /etc/apk/repositories. Replace &lt;branch&gt; with your installed branch, such as v3.23.</p>
            <Code>{`${base}/alpine/<branch>/main\n${base}/alpine/<branch>/community`}</Code>
            {config?.registries.alpine.auth_required !== false ? <>
              <p className="muted">Save credentials in root’s .netrc with permissions 0600. APK also accepts a separate file selected with NETRC=/path/to/file.</p>
              <Code>{apkCredentials(base, username)}</Code>
            </> : <p className="muted">Authentication is disabled for Alpine; no credential file is needed.</p>}
          </div>}
        </div>
      </CardContent>
    </Card>
  )
}
