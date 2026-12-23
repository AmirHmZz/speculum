use crate::{App, cache::Artifact, osv::Identity};
use anyhow::{Context, ensure};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    time::Duration,
};

const INDEX_LIMIT: u64 = 192 * 1024 * 1024;
const RELEASE_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Package {
    name: String,
    version: String,
}

pub(crate) fn is_package(path: &str) -> bool {
    path.starts_with("pool/") && (path.ends_with(".deb") || path.ends_with(".udeb"))
}

pub(crate) async fn osv_identities(app: &App, item: &Artifact, path: &str) -> Vec<Identity> {
    let identities =
        tokio::time::timeout(Duration::from_secs(10), identities(app, item, path)).await;
    let identities = match identities {
        Ok(Ok(identities)) if !identities.is_empty() => identities,
        Ok(Ok(_)) => {
            tracing::warn!(registry=%item.registry, path, "APT package missing from cached repository indexes for OSV check");
            return Vec::new();
        }
        Ok(Err(error)) => {
            tracing::warn!(registry=%item.registry, path, %error, "APT package identity lookup failed for OSV check");
            return Vec::new();
        }
        Err(_) => {
            tracing::warn!(registry=%item.registry, path, "APT package identity lookup timed out for OSV check");
            return Vec::new();
        }
    };
    identities
        .into_iter()
        .map(|(ecosystem, package)| Identity {
            ecosystem,
            name: package.name,
            version: package.version,
        })
        .collect()
}

struct CachedIndex {
    relative_path: String,
    generation: String,
    body_hash: Option<String>,
}

async fn identities(
    app: &App,
    item: &Artifact,
    path: &str,
) -> anyhow::Result<BTreeSet<(String, Package)>> {
    let rows = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT r.relative_path, r.generation, r.body_hash FROM distro_resources r
         JOIN artifacts a ON a.id=r.artifact_id
         WHERE a.registry=? AND a.upstream_identity=? AND r.generation IS NOT NULL
           AND r.relative_path LIKE 'dists/%'
         ORDER BY r.validated_at DESC",
    )
    .bind(&item.registry)
    .bind(&item.upstream_identity)
    .fetch_all(&app.db)
    .await?;
    let indexes: Vec<_> = rows
        .into_iter()
        .map(|(relative_path, generation, body_hash)| CachedIndex {
            relative_path,
            generation,
            body_hash,
        })
        .collect();
    let folder = app.dir.join("distro");
    let pool_path = path.strip_prefix("pool/").unwrap_or(path);
    let pool_path = pool_path.strip_prefix("updates/").unwrap_or(pool_path);
    let component = pool_path.split('/').next().unwrap_or_default();
    let arch = path
        .rsplit_once('_')
        .and_then(|(_, tail)| tail.split_once('.'))
        .map(|(arch, _)| arch);
    let mut identities = BTreeSet::new();
    let mut releases = HashMap::new();
    for index in &indexes {
        let Some((suite, index_path)) = index
            .relative_path
            .strip_prefix("dists/")
            .and_then(|path| path.split_once('/'))
        else {
            continue;
        };
        if !is_package_index(index_path, component, arch) {
            continue;
        }
        let ecosystem = match ecosystem(&item.registry, suite) {
            Some(ecosystem) => ecosystem,
            None => {
                if !releases.contains_key(suite) {
                    releases.insert(suite, read_release(&folder, &indexes, suite).await);
                }
                let Some(release) = releases.get(suite).and_then(Option::as_ref) else {
                    continue;
                };
                let Some(ecosystem) =
                    release.ecosystem(&item.registry, index_path, index.body_hash.as_deref())
                else {
                    continue;
                };
                ecosystem
            }
        };
        match app
            .apt_indexes
            .lookup(folder.join(&index.generation), path, read_packages)
            .await
        {
            Ok(Some(package)) => {
                identities.insert((ecosystem, package));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(index=%index.relative_path, %error, "APT package index lookup failed")
            }
        }
    }
    Ok(identities)
}

fn is_package_index(path: &str, component: &str, arch: Option<&str>) -> bool {
    let Some((index_component, rest)) = path.split_once('/') else {
        return false;
    };
    if index_component != component {
        return false;
    }
    let rest = rest.strip_prefix("debian-installer/").unwrap_or(rest);
    let Some((index_arch, file)) = rest
        .strip_prefix("binary-")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    if arch.is_some_and(|arch| arch != "all" && arch != index_arch) {
        return false;
    }
    matches!(
        file,
        "Packages" | "Packages.gz" | "Packages.xz" | "Packages.zst"
    ) || file.starts_with("by-hash/SHA256/")
        || file.starts_with("by-hash/SHA512/")
}

fn ecosystem(registry: &str, suite: &str) -> Option<String> {
    let codename = suite.split('-').next()?;
    if registry.starts_with("debian") {
        let release = match codename {
            "sid" => "sid",
            "wheezy" => "7",
            "jessie" => "8",
            "stretch" => "9",
            "buster" => "10",
            "bullseye" => "11",
            "bookworm" => "12",
            "trixie" => "13",
            "forky" => "14",
            "duke" => "15",
            _ => return None,
        };
        return Some(format!("Debian:{release}"));
    }
    let release = match codename {
        "trusty" => "14.04:LTS",
        "xenial" => "16.04:LTS",
        "bionic" => "18.04:LTS",
        "focal" => "20.04:LTS",
        "jammy" => "22.04:LTS",
        "noble" => "24.04:LTS",
        "oracular" => "24.10",
        "plucky" => "25.04",
        "questing" => "25.10",
        "resolute" => "26.04:LTS",
        _ => return None,
    };
    Some(format!("Ubuntu:{release}"))
}

struct Release {
    codename: String,
    version: String,
    hashes: HashMap<String, String>,
}

impl Release {
    fn ecosystem(
        &self,
        registry: &str,
        index_path: &str,
        body_hash: Option<&str>,
    ) -> Option<String> {
        // Aliases such as stable can change. Bind the release to the cached index bytes.
        let expected = if let Some((directory, _)) = index_path.split_once("/by-hash/") {
            self.hashes.iter().any(|(path, hash)| {
                path.rsplit_once('/').is_some_and(|(parent, file)| {
                    parent == directory
                        && file.starts_with("Packages")
                        && Some(hash.as_str()) == body_hash
                })
            })
        } else {
            self.hashes
                .get(index_path)
                .is_some_and(|hash| Some(hash.as_str()) == body_hash)
        };
        if !expected {
            return None;
        }
        ecosystem(registry, &self.codename).or_else(|| {
            let (major, minor) = self.version.split_once('.')?;
            if major.is_empty()
                || !major.bytes().all(|byte| byte.is_ascii_digit())
                || !matches!(minor, "04" | "10")
                || !registry.starts_with("ubuntu")
            {
                return None;
            }
            let major_number: u32 = major.parse().ok()?;
            let lts = if major_number.is_multiple_of(2) && minor == "04" {
                ":LTS"
            } else {
                ""
            };
            Some(format!("Ubuntu:{}{lts}", self.version))
        })
    }
}

async fn read_release(folder: &Path, indexes: &[CachedIndex], suite: &str) -> Option<Release> {
    for filename in ["InRelease", "Release"] {
        if let Some(index) = indexes
            .iter()
            .find(|index| index.relative_path == format!("dists/{suite}/{filename}"))
        {
            let path = folder.join(&index.generation);
            if let Ok(Ok(release)) = tokio::task::spawn_blocking(move || parse_release(&path)).await
            {
                return Some(release);
            }
        }
    }
    None
}

fn parse_release(path: &Path) -> anyhow::Result<Release> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= RELEASE_LIMIT,
        "APT Release exceeds size limit"
    );
    let mut release = Release {
        codename: String::new(),
        version: String::new(),
        hashes: HashMap::new(),
    };
    let mut sha256 = false;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.starts_with("-----BEGIN PGP SIGNATURE-----") {
            break;
        }
        if line.starts_with(' ') {
            if sha256 {
                let mut fields = line.split_whitespace();
                if let (Some(hash), Some(_), Some(path)) =
                    (fields.next(), fields.next(), fields.next())
                {
                    release.hashes.insert(path.into(), hash.into());
                }
            }
        } else {
            sha256 = line == "SHA256:";
            if let Some(value) = line.strip_prefix("Codename:") {
                release.codename = value.trim().into();
            } else if let Some(value) = line.strip_prefix("Version:") {
                release.version = value.trim().into();
            }
        }
    }
    Ok(release)
}

fn read_packages(path: &Path) -> anyhow::Result<HashMap<String, Package>> {
    let mut source = BufReader::new(File::open(path)?);
    let reader: Box<dyn Read> = match source.fill_buf()? {
        bytes if bytes.starts_with(b"\x1f\x8b") => {
            Box::new(flate2::read::MultiGzDecoder::new(source))
        }
        bytes if bytes.starts_with(b"\xfd7zXZ\0") => {
            let stream = xz2::stream::Stream::new_stream_decoder(
                128 * 1024 * 1024,
                xz2::stream::CONCATENATED,
            )?;
            Box::new(xz2::read::XzDecoder::new_stream(source, stream))
        }
        bytes if bytes.starts_with(b"\x28\xb5\x2f\xfd") => {
            let mut decoder = zstd::stream::read::Decoder::with_buffer(source)?;
            decoder.window_log_max(26)?;
            Box::new(decoder)
        }
        _ => Box::new(source),
    };
    let mut reader = BufReader::new(reader.take(INDEX_LIMIT + 1));
    let mut packages = HashMap::new();
    let mut stanza = Stanza::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let bytes = reader.read_until(b'\n', &mut line)?;
        ensure!(
            reader.get_ref().limit() != 0,
            "APT package index exceeds size limit"
        );
        let Ok(line) = std::str::from_utf8(&line) else {
            continue;
        };
        let line = line.trim_end_matches(['\r', '\n']);
        if bytes == 0 || line.is_empty() {
            if let Some((path, package)) = stanza.finish()?
                && let Some(old) = packages.insert(path, package.clone())
            {
                ensure!(old == package, "Conflicting APT package identities");
            }
            if bytes == 0 {
                return Ok(packages);
            }
            stanza = Stanza::default();
        } else if let Some((field, value)) = line.split_once(':') {
            let value = value.trim();
            match field {
                "Package" => stanza.name = value.into(),
                "Version" => stanza.version = value.into(),
                "Source" => stanza.source = value.into(),
                "Filename" => stanza.path = value.into(),
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct Stanza {
    name: String,
    version: String,
    source: String,
    path: String,
}

impl Stanza {
    fn finish(self) -> anyhow::Result<Option<(String, Package)>> {
        let path = self.path.strip_prefix("./").unwrap_or(&self.path);
        if !is_package(path) || self.name.is_empty() || self.version.is_empty() {
            return Ok(None);
        }
        let (name, version) = if self.source.is_empty() {
            (self.name, self.version)
        } else if let Some((name, version)) = self.source.split_once(" (") {
            (
                name.into(),
                version
                    .strip_suffix(')')
                    .context("Invalid source version")?
                    .into(),
            )
        } else {
            (self.source, self.version)
        };
        ensure!(
            name.len() <= 255 && version.len() <= 255,
            "APT package identity exceeds size limit"
        );
        ensure!(
            name.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(&byte))
                && version
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+.:-~".contains(&byte)),
            "Invalid APT package identity"
        );
        Ok(Some((path.into(), Package { name, version })))
    }
}
