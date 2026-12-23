use std::collections::HashMap;

pub(super) mod index;

pub(crate) const INDEX_NAMES: [&str; 2] = ["APKINDEX.tar.gz", "Packages.adb"];

#[derive(Clone)]
pub(crate) struct Package {
    pub(crate) origin: String,
    pub(crate) version: String,
    pub(crate) noarch: bool,
}

type Packages = HashMap<String, Package>;
pub(crate) fn release(url: &reqwest::Url) -> Option<&str> {
    let branch = url.path_segments()?.rev().nth(3)?;
    let (major, minor) = branch.strip_prefix('v')?.split_once('.')?;
    [major, minor]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(branch)
}

/// APK packages have versioned filenames; indexes and other repository data may change.
pub fn classify(path: &str) -> (bool, bool) {
    let package = path.ends_with(".apk");
    (package, !package)
}
