//! Project-scoped asset decorations and serialized reference navigation.
use crate::{config, under};
use openidea_plugin::{Error, PickItem, PickPage, host};
use serde::Deserialize;
use std::{
    collections::{BTreeSet, HashMap},
    sync::LazyLock,
};

#[derive(Deserialize)]
struct Config {
    settings_command: String,
    icon_set: String,
    secondary_icon_extensions: Vec<String>,
    picker_page_size: usize,
    labels: HashMap<String, String>,
}

static CFG: LazyLock<Config> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../workbench.json"))
        .expect("Invalid workbench configuration")
});

pub(super) fn label(key: &str) -> &'static str {
    &CFG.labels[key]
}

pub(super) fn settings_command() -> &'static str {
    &CFG.settings_command
}

#[derive(Default)]
pub(super) struct Inventory {
    files: BTreeSet<String>,
    icons_changed: bool,
}

impl Inventory {
    pub(super) fn add(&mut self, rel: &str) {
        if icon(rel).is_some()
            && config()
                .asset_roots
                .iter()
                .any(|root| under(rel, root).is_some())
        {
            self.icons_changed |= self.files.insert(rel.to_owned());
        }
    }

    pub(super) fn removed(&mut self, rel: &str) {
        self.icons_changed |= self.files.remove(rel);
    }

    pub(super) fn remove_tree(&mut self, rel: &str) {
        let prefix = format!("{rel}/");
        let paths: Vec<_> = self
            .files
            .range(prefix.clone()..)
            .take_while(|item| item.starts_with(&prefix))
            .cloned()
            .collect();
        for path in paths {
            self.removed(&path);
        }
        self.removed(rel);
    }

    pub(super) fn publish(&mut self, root: &str) {
        if self.icons_changed {
            let mut selected = self
                .files
                .iter()
                .filter_map(|rel| Some((rel, icon(rel)?)))
                .collect::<Vec<_>>();
            // The host caps each set at 10,000 and all windows together at 4 MiB.
            // Prioritize distinctive Creator assets when the full set cannot fit.
            selected
                .sort_by_key(|(rel, _)| crate::has_extension(rel, &CFG.secondary_icon_extensions));

            let mut items = selected
                .into_iter()
                .take(10_000)
                .map(|(rel, id)| (format!("{root}/{rel}"), id.to_owned()))
                .collect::<Vec<_>>();
            let id = set(root);
            loop {
                match host::set_file_icons(&id, &items) {
                    Ok(()) => {
                        self.icons_changed = false;
                        break;
                    }
                    Err(Error::Invalid(_)) if !items.is_empty() => {
                        items.truncate(items.len() / 2);
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

fn icon(path: &str) -> Option<&'static str> {
    let (_, ext) = path.rsplit_once('.')?;
    config().file_icons.get(ext).map(String::as_str)
}

fn set(root: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    root.hash(&mut hash);
    format!("{}-{:x}", CFG.icon_set, hash.finish())
}

pub(super) fn clear(root: &str) {
    let _ = host::clear_file_decorations(&set(root));
}

// A file path may exceed the host's 256-byte key limit. Return an index into
// the original list and page searchable results for projects with many usages.
pub(super) fn pick_one(title: &str, labels: &[String]) -> Result<Option<usize>, Error> {
    let size = CFG.picker_page_size.clamp(1, 5000);
    let page = |query: &str, cursor: Option<&str>| {
        let start = cursor
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or_default();
        let needle = query.to_lowercase();
        let mut hits = labels
            .iter()
            .enumerate()
            .skip(start)
            .filter(|(_, name)| needle.is_empty() || name.to_lowercase().contains(&needle));
        let items = hits
            .by_ref()
            .take(size)
            .map(|(index, name)| PickItem::new(&index.to_string(), name))
            .collect();
        let next = hits.next().map(|(index, _)| index.to_string());
        PickPage { items, next }
    };
    let initial = page("", None);
    let key = if initial.next.is_none() {
        host::pick(title, &initial.items)?
    } else {
        host::pick_search(title, &initial.items, false, |query, cursor| {
            Ok(page(query, cursor))
        })?
        .and_then(|keys| keys.into_iter().next())
    };
    Ok(key
        .and_then(|key| key.parse::<usize>().ok())
        .filter(|&index| index < labels.len()))
}
