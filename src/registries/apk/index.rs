use super::{Package, Packages};
use anyhow::{Context, Result, ensure};
use flate2::read::{DeflateDecoder, MultiGzDecoder};
use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PACKAGES: usize = 100_000;

pub(in crate::registries) fn read(path: &Path, name: &str) -> Result<Packages> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= MAX_INDEX_BYTES,
        "Alpine index exceeds size limit"
    );
    let source = BufReader::new(file);
    if name == "APKINDEX.tar.gz" {
        let bytes = bounded_read(MultiGzDecoder::new(source))?;
        read_v2(&bytes)
    } else {
        read_v3(source)
    }
}

fn bounded_read(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_INDEX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_INDEX_BYTES,
        "Alpine index exceeds size limit"
    );
    Ok(bytes)
}

fn add(
    packages: &mut Packages,
    name: &str,
    version: &str,
    origin: Option<&str>,
    noarch: bool,
) -> Result<()> {
    let origin = origin.filter(|value| !value.is_empty()).unwrap_or(name);
    if [name, version, origin].iter().any(|value| {
        value.is_empty()
            || value.len() > 255
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+~".contains(&byte))
    }) {
        return Ok(());
    }
    let filename = format!("{name}-{version}.apk");
    let entry = Package {
        origin: origin.into(),
        version: version.into(),
        noarch,
    };
    if let Some(existing) = packages.insert(filename, entry) {
        ensure!(
            existing.origin == origin && existing.version == version && existing.noarch == noarch,
            "Conflicting Alpine index records"
        );
    }
    ensure!(
        packages.len() <= MAX_PACKAGES,
        "Alpine index exceeds package limit"
    );
    Ok(())
}

fn read_v2(bytes: &[u8]) -> Result<Packages> {
    let mut archive = tar::Archive::new(bytes);
    archive.set_ignore_zeros(true);
    for member in archive.entries()? {
        let mut member = member?;
        if member.path_bytes().as_ref() != b"APKINDEX" || !member.header().entry_type().is_file() {
            continue;
        }
        let mut text = String::new();
        member.read_to_string(&mut text)?;
        let mut packages = Packages::new();
        let (mut name, mut version, mut origin, mut noarch) = ("", "", None, false);
        for line in text.lines().chain(std::iter::once("")) {
            if line.is_empty() {
                add(&mut packages, name, version, origin, noarch)?;
                (name, version, origin, noarch) = ("", "", None, false);
            } else if let Some((field, value)) = line.split_once(':') {
                match field {
                    "P" => name = value,
                    "V" => version = value,
                    "o" => origin = Some(value),
                    "A" => noarch = value == "noarch",
                    _ => {}
                }
            }
        }
        return Ok(packages);
    }
    anyhow::bail!("APKINDEX file missing from Alpine index")
}

fn read_v3(mut source: impl Read) -> Result<Packages> {
    let mut magic = [0; 4];
    source.read_exact(&mut magic)?;
    let bytes = match &magic {
        b"ADB." => bounded_read(magic.as_slice().chain(source))?,
        b"ADBd" => bounded_read(DeflateDecoder::new(source))?,
        b"ADBc" => {
            let mut compression = [0; 2];
            source.read_exact(&mut compression)?;
            match compression[0] {
                0 => bounded_read(source)?,
                1 => bounded_read(DeflateDecoder::new(source))?,
                2 => {
                    let mut decoder = zstd::stream::read::Decoder::new(source)?;
                    decoder.window_log_max(26)?;
                    bounded_read(decoder)?
                }
                _ => anyhow::bail!("Unsupported Alpine ADB compression"),
            }
        }
        _ => anyhow::bail!("Invalid Alpine ADB header"),
    };
    parse_adb_index(&bytes).context("Invalid Alpine ADB index")
}

// ADB index schema and value tags are specified by apk-tools (apk-v3(5), adb.h,
// apk_adb.h). Read only the index block and its package identity fields.
fn parse_adb_index(bytes: &[u8]) -> Result<Packages> {
    let block = bytes
        .strip_prefix(b"ADB.indx")
        .context("Wrong ADB schema")?;
    let tag = word(block, 0).context("Missing ADB block header")?;
    let (header, end) = match tag >> 30 {
        0 => (4, tag as usize),
        3 if tag == 0xc000_0000 => {
            let size = u64::from_le_bytes(block.get(8..16).context("Short ADB block")?.try_into()?);
            (16, usize::try_from(size)?)
        }
        _ => anyhow::bail!("Expected ADB index data block"),
    };
    let data = block.get(header..end).context("Invalid ADB block size")?;
    ensure!(
        data.first() == Some(&0),
        "Unsupported ADB compatibility version"
    );
    let root = fields(data, word(data, 4).context("Missing ADB root")?, 0xe)
        .context("Invalid ADB root")?;
    let spec = field(root, 3);
    if spec != 0 {
        let spec = string(data, spec).context("Invalid ADB package name template")?;
        ensure!(
            matches!(
                spec,
                "${name}-${version}.apk" | "${arch}/${name}-${version}.apk"
            ),
            "Unsupported ADB package name template"
        );
    }
    let mut packages = Packages::new();
    let entries = field(root, 2);
    if entries == 0 {
        return Ok(packages);
    }
    let entries = fields(data, entries, 0xd).context("Invalid ADB package array")?;
    ensure!(
        entries.len() / 4 <= MAX_PACKAGES,
        "Alpine index exceeds package limit"
    );
    for entry in entries.as_chunks::<4>().0.iter().skip(1) {
        let package =
            fields(data, u32::from_le_bytes(*entry), 0xe).context("Invalid ADB package record")?;
        let name = string(data, field(package, 1)).context("Missing ADB package name")?;
        let version = string(data, field(package, 2)).context("Missing ADB package version")?;
        let origin = field(package, 7);
        let origin = (origin != 0)
            .then(|| string(data, origin).context("Invalid ADB package origin"))
            .transpose()?;
        let noarch = string(data, field(package, 5)) == Some("noarch");
        add(&mut packages, name, version, origin, noarch)?;
    }
    Ok(packages)
}

fn word(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn field(data: &[u8], index: usize) -> u32 {
    word(data, index * 4).unwrap_or_default()
}

fn fields(data: &[u8], tag: u32, kind: u32) -> Option<&[u8]> {
    let tag_kind = tag >> 28;
    // apk-tools 3.0 can encode an array with the object tag.
    if tag_kind != kind && !(kind == 0xd && tag_kind == 0xe) {
        return None;
    }
    let offset = (tag & 0x0fff_ffff) as usize;
    let count = word(data, offset)? as usize;
    let size = count.checked_mul(4)?;
    (count != 0).then_some(())?;
    data.get(offset..offset.checked_add(size)?)
}

fn string(data: &[u8], tag: u32) -> Option<&str> {
    let offset = (tag & 0x0fff_ffff) as usize;
    let size = match tag >> 28 {
        8 => 1,
        9 => 2,
        10 => 4,
        _ => return None,
    };
    let mut length = [0; 4];
    length[..size].copy_from_slice(data.get(offset..offset + size)?);
    let length = usize::try_from(u32::from_le_bytes(length)).ok()?;
    let start = offset + size;
    std::str::from_utf8(data.get(start..start.checked_add(length)?)?).ok()
}
