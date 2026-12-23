use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type CachedIndexes<T> = VecDeque<(PathBuf, Result<HashMap<String, T>, String>)>;

/// Decoded indexes are keyed by the immutable on-disk generation.
pub(crate) struct IndexCache<T>(Arc<Mutex<CachedIndexes<T>>>);

impl<T> Default for IndexCache<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T: Clone + Send + 'static> IndexCache<T> {
    pub(crate) async fn lookup(
        &self,
        path: PathBuf,
        key: &str,
        read: impl FnOnce(&Path) -> anyhow::Result<HashMap<String, T>> + Send + 'static,
    ) -> anyhow::Result<Option<T>> {
        let cache = self.0.clone();
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut cache = cache.lock().unwrap();
            let entry = if let Some(position) = cache.iter().position(|(key, _)| *key == path) {
                cache.remove(position).unwrap()
            } else {
                let result = read(&path).map_err(|error| error.to_string());
                (path, result)
            };
            let result = entry
                .1
                .as_ref()
                .map(|packages| packages.get(&key).cloned())
                .map_err(|error| anyhow::anyhow!("{error}"));
            cache.push_front(entry);
            cache.truncate(8);
            result
        })
        .await?
    }
}
