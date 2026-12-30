//! Project discovery runs in bounded timer batches, never in a document provider.
use crate::{Cache, config, has_extension, normalize, serialized, under};
use openidea_plugin::{Error, Project, indexing::Edges};
use std::collections::{BTreeSet, HashSet, VecDeque};

pub(super) fn timer(root: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    root.hash(&mut hash);
    format!("{}.{:x}", config().index_timer, hash.finish())
}

#[derive(Default)]
pub(crate) struct Discovery {
    pub started: bool,
    pub retry: bool,
    retries: u32,
    partitions: VecDeque<String>,
    pub paths: BTreeSet<String>,
    queued: HashSet<String>,
}

impl Cache {
    pub(super) fn has_work(&self) -> bool {
        !self.pending.is_empty() || !self.discovery.partitions.is_empty()
    }

    fn discover(&mut self, project: &Project, root: &str, glob: String, can_split: bool) {
        let limit = config().file_limit.clamp(1, 10_000);
        let paths = match project.find_files(&glob, limit) {
            Ok(paths) => paths,
            Err(_) => {
                if self.discovery.retries < config().index_retries {
                    self.discovery.retry = true;
                }
                return;
            }
        };
        if paths.len() >= limit as usize && can_split {
            // The SDK has no cursor. Split a saturated root by configured asset type.
            self.discovery.partitions.extend(
                config()
                    .partition_extensions
                    .iter()
                    .map(|ext| format!("{glob}.{ext}")),
            );
        }
        for path in paths {
            let path = normalize(&path);
            if let Some(rel) = under(&path, root) {
                self.inventory.add(rel);
                if self.accepts(rel) && self.discovery.queued.insert(path.clone()) {
                    self.pending.push_back(path);
                }
            }
        }
    }

    pub(super) fn batch(&mut self, project: &Project, root: &str) {
        let cfg = config();
        let scanning = !self.discovery.started || !self.discovery.partitions.is_empty();
        if !self.discovery.started || (self.discovery.retry && !self.has_work()) {
            if self.discovery.started {
                self.discovery.retries += 1;
            } else {
                self.engine = crate::engine_dirs(project);
            }
            self.discovery.retry = false;
            self.discovery.started = true;
            let globs = cfg
                .asset_roots
                .iter()
                .chain(&self.engine)
                .map(|base| format!("{base}/**/*"))
                .collect::<Vec<_>>();
            for glob in globs {
                self.discover(project, root, glob, true);
            }
        } else if let Some(glob) = self.discovery.partitions.pop_front() {
            self.discover(project, root, glob, false);
        }
        for _ in 0..cfg.batch_size.max(1) {
            let Some(path) = self.pending.pop_front() else {
                break;
            };
            let Some(rel) = under(&path, root) else {
                continue;
            };
            if !self.accepts(rel) {
                continue;
            }
            let engine = self.engine.iter().any(|dir| under(rel, dir).is_some());
            if !engine && !rel.ends_with(&cfg.metadata_suffix) {
                // Excluding *.meta in Project must not break UUID navigation or bundle names.
                // Probe exact siblings, including directory metadata, without scanning the tree.
                let mut asset = rel;
                while !cfg.asset_roots.iter().any(|p| p == asset) {
                    let meta = format!("{root}/{asset}{}", cfg.metadata_suffix);
                    if self.discovery.queued.insert(meta.clone()) {
                        self.pending.push_back(meta);
                    }
                    let Some((parent, _)) = asset.rsplit_once('/') else {
                        break;
                    };
                    asset = parent;
                }
            }
            let source = if has_extension(rel, &cfg.script_extensions)
                || has_extension(rel, &cfg.shader_extensions)
                || serialized::accepts(rel)
                || rel.ends_with(&cfg.metadata_suffix)
            {
                match project.read_file(rel) {
                    Ok(text) if text.len() <= 2 * 1024 * 1024 => text,
                    Err(Error::NotFound(_)) => {
                        self.inventory.removed(rel);
                        self.remove_path(&path);
                        continue;
                    }
                    _ => {
                        self.remove_path(&path);
                        continue;
                    }
                }
            } else {
                String::new()
            };
            self.update(&path, rel, &source);
        }
        // Publish decorations once per discovery pass or completed batch sequence.
        if !self.has_work() || (scanning && self.discovery.partitions.is_empty()) {
            self.inventory.publish(root);
        }
    }

    pub(super) fn remove_tree(&mut self, root: &str, rel: &str) {
        let path = format!("{root}/{rel}");
        let prefix = format!("{path}/");
        let mut removed = self
            .discovery
            .paths
            .range(prefix.clone()..)
            .take_while(|key| key.starts_with(&prefix))
            .cloned()
            .collect::<Vec<_>>();
        removed.push(path.clone());
        for item in removed {
            self.remove_path(&item);
        }
        self.inventory.remove_tree(rel);
        self.pending.retain(|key| {
            if key == &path || key.starts_with(&prefix) {
                self.discovery.queued.remove(key);
                false
            } else {
                true
            }
        });
    }

    pub(super) fn remove_path(&mut self, path: &str) {
        self.discovery.paths.remove(path);
        self.discovery.queued.remove(path);
        self.scripts.remove(path);
        self.shaders.remove(path);
        self.serialized.remove(path);
    }
}

// OpenIDEA validates the combined anchor count and serialized size of the whole graph.
pub(super) fn bounded(mut edges: Edges) -> Edges {
    let mut remaining = 2 * 1024 * 1024;
    let mut fits = |len: usize| {
        if len > remaining {
            return false;
        }
        remaining -= len;
        true
    };
    edges.aliases.truncate(256);
    edges.aliases.retain(|a| {
        a.prefix.ends_with('#')
            && a.target.ends_with('#')
            && a.prefix.len() <= 1024
            && a.target.len() <= 1024
            && fits(a.prefix.len() + a.target.len())
    });
    edges.definitions.truncate(4096);
    edges.references.truncate(4096 - edges.definitions.len());
    edges.markers.truncate(4096);
    for items in [
        &mut edges.definitions,
        &mut edges.references,
        &mut edges.markers,
    ] {
        items.retain(|a| !a.key.is_empty() && a.key.len() <= 1024 && fits(a.key.len() + 32));
    }
    edges
}
