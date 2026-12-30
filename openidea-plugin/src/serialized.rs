//! Creator serializes script types and asset handles as UUIDs. Keep these
//! identifiers out of the host's rename graph, even when they point at a class.
use openidea_plugin::{
    Location, Position, Range,
    indexing::{Alias, Anchor, Edges},
    language_features::CodeLens,
    text::position,
};
use serde::{Deserialize, de::IgnoredAny};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    enabled: bool,
    extensions: Vec<String>,
    metadata_id: String,
    sub_assets: String,
    script_field: String,
    asset_field: String,
    usage_command: String,
    single_usage: String,
    multiple_usages: String,
}

static CONFIG: LazyLock<Config> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../serialized.json"))
        .expect("Invalid serialized asset settings")
});

pub fn usage_command() -> &'static str {
    &CONFIG.usage_command
}

pub fn accepts(path: &str) -> bool {
    CONFIG.enabled
        && (path.ends_with(&crate::config().metadata_suffix)
            || crate::has_extension(path, &CONFIG.extensions))
}

fn script(path: &str) -> bool {
    crate::has_extension(path, &crate::config().script_extensions)
}

// The 22- and 23-character forms retain 2 or 5 hex digits respectively.
// Each following Base64 digit adds six bits to the same 128-bit identifier.
// Subresources share their originating file, even when its metadata lists
// only the root UUID. Some importers also give subresources independent IDs.
fn uuid(value: &str) -> Option<u128> {
    let raw = if let Some((base, suffix)) = value.split_once('@') {
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'@'))
        {
            return None;
        }
        base
    } else {
        value
    };
    if !raw.is_ascii() {
        return None;
    }
    let prefix = match raw.len() {
        36 if raw.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        }) =>
        {
            return u128::from_str_radix(&raw.replace('-', ""), 16).ok();
        }
        32 => 32,
        23 => 5,
        22 => 2,
        _ => return None,
    };
    let (head, tail) = raw.split_at(prefix);
    if !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut id = u128::from_str_radix(head, 16).ok()?;
    for b in tail.bytes() {
        let digit = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        id = (id << 6) | u128::from(digit);
    }
    Some(id)
}

fn metadata_ids(value: &serde_json::Value, ids: &mut BTreeSet<u128>) {
    if let Some(id) = value[&CONFIG.metadata_id].as_str().and_then(uuid) {
        ids.insert(id);
    }
    if let Some(children) = value[&CONFIG.sub_assets].as_object() {
        for child in children.values() {
            metadata_ids(child, ids);
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum Kind {
    Asset,
    Script,
}

impl Kind {
    fn field(field: &str) -> Option<Self> {
        if field == CONFIG.script_field {
            Some(Self::Script)
        } else if field == CONFIG.asset_field {
            Some(Self::Asset)
        } else {
            None
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Script => "script",
            Self::Asset => "asset",
        }
    }
}

type Key = (u128, Kind);

// Validate JSON once without constructing its object tree. Creator writes
// these keys and UUIDs literally. Escaped quotes in arbitrary string values
// cannot form a complete, unescaped property name. Advance the UTF-16 cursor
// in source order, including for minified scenes containing non-ASCII names.
fn references(source: &str, mut visit: impl FnMut(Key, Range)) {
    if serde_json::from_str::<IgnoredAny>(source).is_err() {
        return;
    }
    let mut cursor = 0;
    let mut at = Position::default();
    let mut count = 0;
    for (offset, _) in source.match_indices('"') {
        let Some((field, rest)) = source[offset + 1..].split_once('"') else {
            break;
        };
        let Some(kind) = Kind::field(field) else {
            continue;
        };
        let Some(value) = rest
            .trim_start()
            .strip_prefix(':')
            .and_then(|s| s.trim_start().strip_prefix('"'))
        else {
            continue;
        };
        let Some((raw, _)) = value.split_once('"') else {
            continue;
        };
        let Some(id) = uuid(raw) else {
            continue;
        };
        let start = source.len() - value.len();
        let step = position(&source[cursor..start], start - cursor);
        at.line += step.line;
        at.character = if step.line == 0 {
            at.character + step.character
        } else {
            step.character
        };
        let end = Position::new(at.line, at.character + raw.len() as u32);
        visit((id, kind), Range::new(at, end));
        cursor = start + raw.len();
        at = end;
        count += 1;
        if count == 4096 {
            break;
        }
    }
}

// Resolve the token in the live buffer without parsing a whole scene on click.
fn reference_at(source: &str, pos: usize, meta: bool) -> Option<Key> {
    let (before, _) = source.get(..pos)?.rsplit_once('"')?;
    let start = before.len() + 1;
    let raw = source[start..].split_once('"')?.0;
    let key = before
        .trim_end()
        .strip_suffix(':')?
        .trim_end()
        .strip_suffix('"')?
        .rsplit_once('"')?
        .1;
    let kind = if meta && key == CONFIG.metadata_id {
        Kind::Asset
    } else {
        Kind::field(key)?
    };
    Some((uuid(raw)?, kind))
}

#[derive(Default)]
struct File {
    class: Option<Range>,
    keys: BTreeSet<Key>,
}

/// Project-local join tables. A scene, a script, and its metadata may arrive
/// in any order. Replacing one file never invalidates the other two records.
#[derive(Default)]
pub struct Index {
    files: HashMap<Arc<str>, File>,
    ids: HashMap<Arc<str>, BTreeSet<u128>>,
    targets: HashMap<u128, BTreeSet<Arc<str>>>,
    uses: HashMap<Key, BTreeMap<Arc<str>, Vec<Range>>>,
}

impl Index {
    pub fn update(&mut self, path: &str, source: &str) -> Edges {
        let mut edges = Edges::default();
        if !CONFIG.enabled {
            return edges;
        }
        let path: Arc<str> = crate::normalize(path).into();
        self.forget(&path);
        if source.len() > 2 * 1024 * 1024 {
            return edges;
        }
        if let Some(asset) = path.strip_suffix(&crate::config().metadata_suffix) {
            let Ok(meta) = serde_json::from_str::<serde_json::Value>(source) else {
                return edges;
            };
            let mut ids = BTreeSet::new();
            metadata_ids(&meta, &mut ids);
            if !ids.is_empty() {
                let asset: Arc<str> = asset.into();
                let target = format!("cocos:file:{asset}#");
                for id in &ids {
                    self.targets.entry(*id).or_default().insert(asset.clone());
                    if target.len() <= 1024 && edges.aliases.len() < 256 {
                        edges.aliases.push(Alias {
                            prefix: format!("cocos:uuid:{id:032x}#"),
                            target: target.clone(),
                        });
                    }
                }
                self.ids.insert(asset, ids);
            }
            return edges;
        }

        let mut file = File::default();
        if script(&path) {
            file.class = crate::scripts::component_range(&path, source);
        } else if accepts(&path) {
            references(source, |key @ (id, kind), range| {
                file.keys.insert(key);
                self.uses
                    .entry(key)
                    .or_default()
                    .entry(path.clone())
                    .or_default()
                    .push(range);
                // Markers do not participate in the host's Rename operation.
                edges.markers.push(Anchor {
                    key: format!("cocos:uuid:{id:032x}#{}", kind.suffix()),
                    range,
                });
            });
        }
        let at = file.class.unwrap_or_default().start;
        for kind in [Kind::Asset, Kind::Script] {
            if kind == Kind::Script && !script(&path) {
                continue;
            }
            let key = format!("cocos:file:{path}#{}", kind.suffix());
            if key.len() <= 1024 {
                // A zero-width definition is a navigation target only.
                edges.definitions.push(Anchor {
                    key,
                    range: Range::new(at, at),
                });
            }
        }
        self.files.insert(path, file);
        edges
    }

    pub fn remove(&mut self, path: &str) {
        self.forget(&crate::normalize(path));
    }

    fn forget(&mut self, path: &str) {
        if let Some(asset) = path.strip_suffix(&crate::config().metadata_suffix) {
            if let Some(ids) = self.ids.remove(asset) {
                for id in ids {
                    if let Some(paths) = self.targets.get_mut(&id) {
                        paths.remove(asset);
                        if paths.is_empty() {
                            self.targets.remove(&id);
                        }
                    }
                }
            }
        } else if let Some(file) = self.files.remove(path) {
            for key in file.keys {
                if let Some(users) = self.uses.get_mut(&key) {
                    users.remove(path);
                    if users.is_empty() {
                        self.uses.remove(&key);
                    }
                }
            }
        }
    }

    pub fn definition(&self, path: &str, text: &str, pos: usize) -> Vec<Location> {
        if !accepts(path) {
            return vec![];
        }
        let Some((id, kind)) =
            reference_at(text, pos, path.ends_with(&crate::config().metadata_suffix))
        else {
            return vec![];
        };
        self.targets
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|target| kind == Kind::Asset || script(target))
            .filter_map(|target| {
                self.files.get(target).map(|file| Location {
                    path: target.to_string(),
                    range: file.class.unwrap_or_default(),
                })
            })
            .take(256)
            .collect()
    }

    fn sites<'a>(&'a self, path: &str) -> impl Iterator<Item = (&'a Arc<str>, &'a Vec<Range>)> {
        let is_script = script(path);
        self.ids
            .get(path)
            .into_iter()
            .flatten()
            .flat_map(move |id| {
                [Kind::Asset, Kind::Script]
                    .into_iter()
                    .filter(move |kind| is_script || *kind == Kind::Asset)
                    .filter_map(move |kind| self.uses.get(&(*id, kind)))
                    .flatten()
            })
    }

    pub fn usages(&self, path: &str) -> Vec<Location> {
        let path = crate::normalize(path);
        let asset = path
            .strip_suffix(&crate::config().metadata_suffix)
            .unwrap_or(&path);
        if !self.files.contains_key(asset) {
            return vec![];
        }
        let mut locations: Vec<_> = self
            .sites(asset)
            .flat_map(|(file, ranges)| {
                ranges.iter().map(move |range| Location {
                    path: file.to_string(),
                    range: *range,
                })
            })
            .collect();
        locations.sort_unstable_by(|a, b| a.path.cmp(&b.path).then(a.range.cmp(&b.range)));
        locations
    }

    pub fn code_lenses(&self, path: &str, text: &str) -> Vec<CodeLens> {
        if !script(path) {
            return vec![];
        }
        let path = crate::normalize(path);
        if !self.files.contains_key(path.as_str()) {
            return vec![];
        }
        let count: usize = self.sites(&path).map(|(_, ranges)| ranges.len()).sum();
        if count == 0 {
            return vec![];
        }
        let Some(range) = crate::scripts::component_range(&path, text) else {
            return vec![];
        };
        let title = if count == 1 {
            CONFIG.single_usage.clone()
        } else {
            CONFIG
                .multiple_usages
                .replace("{count}", &count.to_string())
        };
        vec![CodeLens {
            range,
            title,
            command: usage_command().into(),
            argument: Some(path),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "D:/Game/assets/Hero.ts";
    const META: &str = "D:/Game/assets/Hero.ts.meta";
    const CLASS: &str = "class Helper {}\n/*👋*/ @_decorator.ccclass('Avatar') export class Hero extends Component {}";
    const SCENE: &str = "D:/Game/assets/Intro.scene";
    const DATA: &str = r#"{"uuid":"fc991dd7-0033-4b80-9d41-c8a86a702e59"}"#;
    const CONTENT: &str = r#"[{"_name":"🎮","__type__":"fc9913XADNLgJ1ByKhqcC5Z"},
{"__type__":"fcmR3XADNLgJ1ByKhqcC5Z"},{"__type__":"cc.Node"}]"#;

    #[test]
    fn canonical_compressed_and_subresource_ids() {
        let expected = Some(0xfc991dd700334b809d41c8a86a702e59);
        for id in [
            "FC991DD7-0033-4B80-9D41-C8A86A702E59",
            "fc991dd700334b809d41c8a86a702e59",
            "fc9913XADNLgJ1ByKhqcC5Z",
            "fcmR3XADNLgJ1ByKhqcC5Z",
            "fcmR3XADNLgJ1ByKhqcC5Z@f9941",
        ] {
            assert_eq!(uuid(id), expected, "{id}");
        }
        assert_eq!(uuid("ff////////////////////"), Some(u128::MAX));
        for bad in [
            "cc.Sprite",
            "cc.Node",
            "fcmR3XADNLgJ1ByKhqcC5Z@",
            "fcmR3XADNLgJ1ByKhqcC5!",
            "zcmR3XADNLgJ1ByKhqcC5Z",
            "😀000000000000000000",
            "fc991dd70033-4b80-9d41-c8a86a702e59-",
        ] {
            assert_eq!(uuid(bad), None);
        }
    }

    #[test]
    fn joins_all_arrival_orders_without_exposing_uuid_to_rename() {
        let files = [(SCRIPT, CLASS), (META, DATA), (SCENE, CONTENT)];
        let pos = CONTENT.find("fc991").unwrap();
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut index = Index::default();
            let mut edges: [Edges; 3] = Default::default();
            for i in order {
                edges[i] = index.update(files[i].0, files[i].1);
            }
            let def = index.definition(SCENE, CONTENT, pos + 4);
            assert_eq!(def.len(), 1);
            assert_eq!(def[0].path, SCRIPT);
            assert_eq!(
                def[0].range.start,
                position(CLASS, CLASS.find("Hero").unwrap())
            );
            let sites = index.usages(SCRIPT);
            assert_eq!(sites.len(), 2);
            assert_eq!(sites[0].range.start, position(CONTENT, pos));
            assert_eq!(
                sites[1].range.start,
                position(CONTENT, CONTENT.find("fcmR").unwrap())
            );
            assert_eq!(sites, index.usages(META));
            assert!(edges[2].references.is_empty());
            assert_eq!(edges[2].markers.len(), 2);
            let alias = &edges[1].aliases[0];
            let key = edges[2].markers[0]
                .key
                .replace(&alias.prefix, &alias.target);
            let anchor = edges[0].definitions.iter().find(|a| a.key == key).unwrap();
            assert_eq!(anchor.range.start, anchor.range.end);
            assert_eq!(anchor.range.start, def[0].range.start);
            let lens = index.code_lenses(SCRIPT, CLASS).pop().unwrap();
            assert_eq!(lens.command, "cocos.find-usages");
            assert_eq!(lens.argument.as_deref(), Some(SCRIPT));
            assert_eq!(lens.range, def[0].range);
            assert!(lens.title.starts_with('2'));
            assert!(index.code_lenses(SCENE, CONTENT).is_empty());
            assert!(
                index
                    .definition(SCENE, CONTENT, CONTENT.find("cc.Node").unwrap())
                    .is_empty()
            );
        }
    }

    #[test]
    fn updates_removals_and_live_buffers_are_independent() {
        let mut index = Index::default();
        let pos = CONTENT.find("fc991").unwrap();
        index.update(SCENE, CONTENT);
        index.update(META, DATA);
        index.update(SCRIPT, CLASS);
        index.update(SCENE, CONTENT);
        assert_eq!(index.usages(SCRIPT).len(), 2);
        let changed = format!("\n\n{CLASS}");
        assert_eq!(index.code_lenses(SCRIPT, &changed)[0].range.start.line, 3);
        index.remove(SCRIPT);
        assert!(index.definition(SCENE, CONTENT, pos).is_empty());
        assert!(index.usages(SCRIPT).is_empty());
        assert!(index.code_lenses(SCRIPT, CLASS).is_empty());
        index.update(SCRIPT, CLASS);
        assert_eq!(index.usages(SCRIPT).len(), 2);
        index.remove(META);
        assert!(index.definition(SCENE, CONTENT, pos).is_empty());
        index.update(META, DATA);
        index.update(META, &DATA.replace("fc99", "aa99"));
        assert!(index.definition(SCENE, CONTENT, pos).is_empty());
        index.update(META, DATA);
        index.update(SCENE, "{broken json");
        assert!(index.usages(SCRIPT).is_empty());
        index.update(SCENE, CONTENT);
        index.remove(SCENE);
        assert!(index.code_lenses(SCRIPT, CLASS).is_empty());
        assert!(index.uses.is_empty());
    }

    #[test]
    fn subassets_and_binary_files_resolve_to_the_source_file() {
        let mut index = Index::default();
        let image = "D:/Game/assets/Hero.png";
        let prefab = "D:/Game/assets/Hero.prefab";
        let metadata = r#"{
            "uuid":"fc991dd7-0033-4b80-9d41-c8a86a702e59",
            "subMetas":{"frame":{"uuid":"734fb57d-096e-43fa-9911-289b316b8d11"}},
            "userData":{"uuid":"b711d2c0-8dfd-45b9-a19e-baedf78eac32"}
        }"#;
        let text = r#"[
            {"__uuid__":"fcmR3XADNLgJ1ByKhqcC5Z@f9941"},
            {"__uuid__":"734fb57d-096e-43fa-9911-289b316b8d11"},
            {"__type__":"fcmR3XADNLgJ1ByKhqcC5Z"},
            {"__uuid__":"b711d2c0-8dfd-45b9-a19e-baedf78eac32"},
            {"note":"\"__uuid__\":\"fcmR3XADNLgJ1ByKhqcC5Z\""}
        ]"#;
        index.update(image, "");
        index.update(&format!("{image}.meta"), metadata);
        index.update(prefab, text);
        assert_eq!(index.usages(image).len(), 2);
        for id in ["@f9941", "734fb57d"] {
            let result = index.definition(prefab, text, text.find(id).unwrap());
            assert_eq!(result[0].path, image);
        }
        for id in ["b711d2c0", "type__"] {
            assert!(
                index
                    .definition(prefab, text, text.find(id).unwrap())
                    .is_empty()
            );
        }
        assert!(
            index
                .definition(prefab, text, text.find("__type__").unwrap() + 12)
                .is_empty()
        );
        assert!(
            index
                .definition("Game.json", text, text.find("@f9941").unwrap())
                .is_empty()
        );
    }

    #[test]
    fn large_minified_scenes_use_bounded_markers_and_utf16_columns() {
        let mut index = Index::default();
        let row = r#"{"name":"🌍","__type__":"fc9913XADNLgJ1ByKhqcC5Z"}"#;
        let text = format!("[{}]", vec![row; 6000].join(","));
        let edges = index.update(SCENE, &text);
        assert_eq!(edges.markers.len(), 4096);
        let last = text.match_indices("fc991").nth(4095).unwrap().0;
        assert_eq!(
            edges.markers.last().unwrap().range.start,
            position(&text, last)
        );
        assert!(
            index
                .update(SCENE, &"x".repeat(2 * 1024 * 1024 + 1))
                .markers
                .is_empty()
        );
        assert!(index.uses.is_empty());
    }
}
