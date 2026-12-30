mod discovery;
mod scripts;
mod serialized;
mod shaders;
#[cfg(test)]
mod tests;
mod workbench;

use openidea_plugin::{
    Context, Diagnostic, Error, Event, EventKind, FileKind, Invocation, Location, Plugin, Position,
    Project,
    diagnostics::DiagnosticsProvider,
    host,
    hover::{Hover, HoverProvider},
    indexing::{self, DocumentIndexer, Edges},
    language_features::{
        CodeLens, DocumentSymbol, Injection, Injections, LanguageFeatures, SignatureHelp,
    },
    providers::{CompletionItem, Document, Providers},
    semantic_tokens::{SemanticToken, SemanticTokens},
    text::offset,
};
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    sync::LazyLock,
};

#[derive(Deserialize)]
struct Config {
    asset_roots: Vec<String>,
    ignored_dirs: Vec<String>,
    project_markers: Vec<String>,
    minimum_version: semver::Version,
    unity_markers: Vec<String>,
    unity_settings_dir: String,
    unity_manifest: String,
    package_file: String,
    index_timer: String,
    index_scheduled: String,
    project_required: String,
    plugin_id: String,
    settings_file: String,
    index_backoff_ms: u32,
    index_retries: u32,
    metadata_suffix: String,
    file_icons: HashMap<String, String>,
    partition_extensions: Vec<String>,
    script_extensions: Vec<String>,
    shader_extensions: Vec<String>,
    shader_languages: Vec<String>,
    engine_setting: String,
    engine_subdirectories: Vec<String>,
    reindex_command: String,
    index_delay_ms: u32,
    batch_size: usize,
    file_limit: u32,
}

fn config() -> &'static Config {
    static CONFIG: LazyLock<Config> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../config.json")).expect("Invalid project configuration")
    });
    &CONFIG
}

fn normalize(path: &str) -> String {
    path.replace('\\', "/")
}

fn is_cocos(project: &Project) -> bool {
    // On case-insensitive filesystems Unity's Assets also satisfies a stat of assets.
    // A Unity marker wins even when both package managers or both engines are present.
    let cfg = config();
    if cfg
        .unity_markers
        .iter()
        .any(|path| project.exists(path).unwrap_or(true))
        || (project.exists(&cfg.unity_settings_dir).unwrap_or(true)
            && project.exists(&cfg.unity_manifest).unwrap_or(true))
    {
        return false;
    }
    if !cfg.asset_roots.iter().any(|root| {
        project
            .stat(root)
            .is_ok_and(|s| s.kind == FileKind::Directory)
    }) {
        return false;
    }
    // A manifest may be absent while Creator is generating the project. An
    // explicit version is authoritative, including when generated types exist.
    let mut found = false;
    for name in &cfg.project_markers {
        let Ok(stat) = project.stat(name) else {
            continue;
        };
        if stat.kind != FileKind::File {
            continue;
        }
        found = true;
        if name == &cfg.package_file
            && stat.size <= 1024 * 1024
            && let Ok(source) = project.read_file(name)
            && let Ok(package) =
                serde_json::from_str::<serde_json::Value>(source.trim_start_matches('\u{feff}'))
            && let Some(version) = package.pointer("/creator/version")
        {
            return version
                .as_str()
                .and_then(|text| semver::Version::parse(text.trim()).ok())
                .is_some_and(|version| version >= cfg.minimum_version);
        }
    }
    found
}

fn engine_dirs(project: &Project) -> Vec<String> {
    // Windowless index timers only see global SDK settings. Check the project override first.
    let key = &config().engine_setting;
    let path = normalize(
        &project
            .read_file(&config().settings_file)
            .ok()
            .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
            .and_then(|doc| {
                doc.get("plugins")?
                    .get(&config().plugin_id)?
                    .get(key)?
                    .as_str()
                    .map(str::to_owned)
            })
            .or_else(|| host::setting_string(key))
            .unwrap_or_default(),
    );
    let base = path.trim_end_matches('/');
    if base.is_empty()
        || base.starts_with('/')
        || base.contains(':')
        || base.split('/').any(|p| p == "..")
    {
        return vec![];
    }
    config()
        .engine_subdirectories
        .iter()
        .map(|s| format!("{base}/{s}"))
        .collect()
}

fn under<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    path.strip_prefix(root.trim_end_matches('/'))?
        .strip_prefix('/')
}

#[derive(Default)]
struct Cache {
    generation: Option<u64>,
    scripts: scripts::Index,
    shaders: shaders::Index,
    serialized: serialized::Index,
    discovery: discovery::Discovery,
    inventory: workbench::Inventory,
    engine: Vec<String>,
    pending: VecDeque<String>,
}

impl Cache {
    fn accepts(&self, rel: &str) -> bool {
        !rel.split('/')
            .any(|part| config().ignored_dirs.iter().any(|d| d == part))
            && config()
                .asset_roots
                .iter()
                .chain(&self.engine)
                .any(|d| under(rel, d).is_some())
    }

    fn update(&mut self, path: &str, rel: &str, source: &str) -> Edges {
        self.discovery.paths.insert(path.to_owned());
        self.inventory.add(rel);
        // An engine distribution may itself contain an editor/assets tree.
        // Never offer those files as loadable game assets.
        let mut edges = if self.engine.iter().any(|dir| under(rel, dir).is_some()) {
            Edges::default()
        } else {
            self.scripts.update(path, source)
        };
        if !self.engine.iter().any(|dir| under(rel, dir).is_some()) {
            let assets = self.serialized.update(path, source);
            edges.definitions.extend(assets.definitions);
            edges.references.extend(assets.references);
            edges.aliases.extend(assets.aliases);
            edges.markers.extend(assets.markers);
        }
        if has_extension(path, &config().shader_extensions) {
            let shader = self.shaders.update(path, source);
            edges.definitions.extend(shader.definitions);
            edges.references.extend(shader.references);
            edges.aliases.extend(shader.aliases);
            edges.markers.extend(shader.markers);
        }
        discovery::bounded(edges)
    }
}

fn has_extension(path: &str, extensions: &[String]) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| extensions.iter().any(|e| e == ext))
}

#[derive(Default)]
struct Cocos {
    projects: HashMap<String, Cache>,
}

impl Cocos {
    fn has_project(&self) -> bool {
        match host::invoking_project() {
            Some(project) => project
                .root()
                .is_ok_and(|root| self.projects.contains_key(&normalize(&root))),
            None => !self.projects.is_empty(),
        }
    }

    fn track(&mut self, project: &Project) -> Option<String> {
        let root = normalize(&project.root().ok()?);
        let generation = project.generation().ok();
        if let Some(cache) = self.projects.get_mut(&root)
            && cache.generation != generation
        {
            if !is_cocos(project) {
                self.untrack(&root);
                return None;
            }
            cache.generation = generation;
        }
        if !self.projects.contains_key(&root) {
            if !is_cocos(project) {
                return None;
            }
            self.projects.insert(
                root.clone(),
                Cache {
                    generation,
                    ..Cache::default()
                },
            );
            let _ = host::schedule(&discovery::timer(&root), config().index_delay_ms);
        }
        Some(root)
    }

    fn cache(&mut self, path: &str) -> Option<&mut Cache> {
        let project = host::project_of(path)?;
        let root = self.track(&project)?;
        self.projects.get_mut(&root)
    }

    fn shader_cache(&mut self, doc: &Document) -> Option<&shaders::Index> {
        if !config().shader_languages.contains(&doc.language) {
            return None;
        }
        Some(&self.cache(&doc.path)?.shaders)
    }

    fn warm(&mut self, id: &str) {
        let Some(root) = self
            .projects
            .keys()
            .find(|root| discovery::timer(root) == id)
            .cloned()
        else {
            return;
        };
        let Some(project) =
            host::project_of(&root).filter(|p| p.root().is_ok_and(|r| normalize(&r) == root))
        else {
            self.untrack(&root);
            return;
        };
        if !is_cocos(&project) {
            self.untrack(&root);
            return;
        }
        let cache = self.projects.get_mut(&root).unwrap();
        cache.batch(&project, &root);
        if cache.has_work() || cache.discovery.retry {
            let delay = if cache.has_work() {
                config().index_delay_ms
            } else {
                config().index_backoff_ms
            };
            let _ = host::schedule(id, delay);
        }
    }

    fn untrack(&mut self, root: &str) {
        if self.projects.remove(root).is_some() {
            host::cancel_schedule(&discovery::timer(root));
            workbench::clear(root);
        }
    }

    fn changes(&mut self, project: &Project, changes: &openidea_plugin::FilesChanged) {
        let Ok(root) = project.root() else { return };
        let root = normalize(&root);
        if !is_cocos(project) {
            if self.projects.contains_key(&root) {
                self.untrack(&root);
            }
            return;
        }
        self.track(project);
        let Some(cache) = self.projects.get_mut(&root) else {
            return;
        };
        for file in &changes.removed {
            let file = normalize(file);
            let rel = under(&file, &root).unwrap_or(&file);
            cache.remove_tree(&root, rel);
        }
        let created = changes.created.iter().map(|path| (path, true));
        let modified = changes.modified.iter().map(|path| (path, false));
        for (file, created) in created.chain(modified) {
            let file = normalize(file);
            let rel = under(&file, &root).unwrap_or(&file);
            if created
                && project
                    .stat(rel)
                    .is_ok_and(|s| s.kind == FileKind::Directory)
            {
                continue;
            }
            cache.inventory.add(rel);
            if cache.accepts(rel) {
                cache.pending.push_front(format!("{root}/{rel}"));
            }
        }
        cache.inventory.publish(&root);
        if !cache.pending.is_empty() {
            let _ = host::schedule(&discovery::timer(&root), config().index_delay_ms);
        }
    }
}

impl Plugin for Cocos {
    fn activate(&mut self, _: &Context) -> Result<(), Error> {
        for kind in [
            EventKind::FileOpened,
            EventKind::EditorFocused,
            EventKind::ProjectTreeExpanded,
            EventKind::FilesChanged,
            EventKind::SettingsChanged,
            EventKind::ProjectClosed,
        ] {
            host::subscribe(kind)?;
        }
        for project in host::projects().unwrap_or_default() {
            self.track(&project);
        }
        Ok(())
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        for event in events {
            match event {
                Event::Timer(id) if id.starts_with(&config().index_timer) => self.warm(id),
                Event::ProjectClosed(root) => {
                    let root = normalize(root);
                    self.untrack(&root);
                }
                Event::FilesChanged(changes) => {
                    let project = match changes.project.as_deref() {
                        Some(path) => host::project_of(path).filter(|p| {
                            p.root()
                                .is_ok_and(|root| normalize(&root) == normalize(path))
                        }),
                        None => ctx.project(),
                    };
                    if let Some(project) = project {
                        self.changes(&project, changes);
                    }
                }
                Event::Other { kind, .. } if kind == "settings-changed" => {
                    let projects = match ctx.project() {
                        Some(project) => vec![project],
                        None => host::projects().unwrap_or_default(),
                    };
                    for project in projects {
                        if let Ok(root) = project.root() {
                            let root = normalize(&root);
                            if self.projects.contains_key(&root) {
                                if !is_cocos(&project) {
                                    self.untrack(&root);
                                    continue;
                                }
                                self.projects.remove(&root);
                                workbench::clear(&root);
                            }
                        }
                        self.track(&project);
                    }
                }
                Event::EditorFocused(_) | Event::FileOpened(_) => {
                    if let Some(project) = ctx.project() {
                        self.track(&project);
                    }
                }
                Event::Other { kind, .. } if kind == "project-tree-expanded" => {
                    if let Some(project) = ctx.project() {
                        self.track(&project);
                    }
                }
                _ => {}
            }
        }
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let project = ctx.project().ok_or(config().project_required.as_str())?;
        if !is_cocos(&project) {
            return Err(config().project_required.clone().into());
        }
        let root = self
            .track(&project)
            .ok_or(config().project_required.as_str())?;
        if id == serialized::usage_command() {
            let path = arg
                .map(normalize)
                .or_else(|| selected_path(ctx))
                .ok_or(workbench::label("asset_required"))?;
            let locations = self.projects[&root].serialized.usages(&path);
            return open_usage(&root, &locations);
        }
        if id == config().reindex_command {
            self.projects.remove(&root);
            workbench::clear(&root);
            self.track(&project);
            return Ok(Some(config().index_scheduled.clone()));
        }
        if id == workbench::settings_command() {
            host::open_settings(None)?;
            return Ok(None);
        }
        Err(Error::Invalid(format!("Unknown command: {id}")))
    }
}

fn selected_path(ctx: &Invocation) -> Option<String> {
    ctx.selected_paths()
        .first()
        .map(|p| normalize(p))
        .or_else(|| ctx.editor().map(|editor| normalize(&editor.path())))
}

fn open_usage(root: &str, locations: &[Location]) -> Result<Option<String>, Error> {
    let (valid, items): (Vec<_>, Vec<_>) = locations
        .iter()
        .filter_map(|location| {
            let file = under(&location.path, root)?;
            let pos = location.range.start;
            Some((
                location,
                format!("{file}:{}:{}", pos.line + 1, pos.character + 1),
            ))
        })
        .unzip();
    let selected = match items.as_slice() {
        [] => return Ok(Some(workbench::label("no_usages").into())),
        [_] => Some(0),
        _ => workbench::pick_one(workbench::label("usage_picker"), &items)?,
    };
    if let Some(location) = selected.and_then(|index| valid.get(index)) {
        host::open_location(
            &location.path,
            location.range.start.line,
            location.range.start.character,
        )?;
    }
    Ok(None)
}

impl DocumentIndexer for Cocos {
    fn index(&mut self, doc: &indexing::Document) -> Edges {
        if doc.text.len() > 2 * 1024 * 1024 {
            return Edges::default();
        }
        let Some(project) = host::project_of(&doc.path) else {
            return Edges::default();
        };
        let Some(root) = self.track(&project) else {
            return Edges::default();
        };
        let path = normalize(&doc.path);
        let Some(rel) = under(&path, &root) else {
            return Edges::default();
        };
        let cache = self.projects.get_mut(&root).unwrap();
        if !cache.accepts(rel) {
            return Edges::default();
        }
        cache.update(&path, rel, &doc.text)
    }
}

impl Providers for Cocos {
    fn completion(&mut self, doc: &Document, at: Position, _: Option<&str>) -> Vec<CompletionItem> {
        let Some(pos) = offset(&doc.text, at) else {
            return vec![];
        };
        let Some(cache) = self.cache(&doc.path) else {
            return vec![];
        };
        let path = normalize(&doc.path);
        if config().shader_languages.contains(&doc.language) {
            cache.shaders.complete(&path, &doc.text, pos)
        } else if has_extension(&path, &config().script_extensions) {
            cache.scripts.complete(&path, &doc.text, pos)
        } else {
            vec![]
        }
    }

    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        let Some(pos) = offset(&doc.text, at) else {
            return vec![];
        };
        let Some(cache) = self.cache(&doc.path) else {
            return vec![];
        };
        let path = normalize(&doc.path);
        if config().shader_languages.contains(&doc.language) {
            return cache.shaders.definition(&path, &doc.text, pos);
        }
        if serialized::accepts(&path) {
            return cache.serialized.definition(&path, &doc.text, pos);
        }
        if has_extension(&path, &config().script_extensions) {
            return cache.scripts.definition(&path, &doc.text, pos);
        }
        vec![]
    }
}

impl HoverProvider for Cocos {
    fn hover(&mut self, doc: &Document, at: Position) -> Option<Hover> {
        self.shader_cache(doc)?
            .hover(&normalize(&doc.path), &doc.text, offset(&doc.text, at)?)
    }
}

impl LanguageFeatures for Cocos {
    fn code_lenses(&mut self, doc: &Document) -> Vec<CodeLens> {
        let Some(cache) = self.cache(&doc.path) else {
            return vec![];
        };
        cache
            .serialized
            .code_lenses(&normalize(&doc.path), &doc.text)
    }
    fn signature_help(&mut self, doc: &Document, at: Position) -> Option<SignatureHelp> {
        self.shader_cache(doc)?.signature_help(
            &normalize(&doc.path),
            &doc.text,
            offset(&doc.text, at)?,
        )
    }
    fn document_symbols(&mut self, doc: &Document) -> Vec<DocumentSymbol> {
        self.shader_cache(doc)
            .map(|_| shaders::document_symbols(doc))
            .unwrap_or_default()
    }
}

impl Injections for Cocos {
    fn injections(&mut self, doc: &Document) -> Vec<Injection> {
        self.shader_cache(doc)
            .map(|_| shaders::injections(doc))
            .unwrap_or_default()
    }
}
impl DiagnosticsProvider for Cocos {
    fn diagnostics(&mut self, doc: &Document) -> Vec<Diagnostic> {
        self.shader_cache(doc)
            .map(|_| shaders::diagnostics(doc))
            .unwrap_or_default()
    }
}
impl SemanticTokens for Cocos {
    fn semantic_tokens(&mut self, doc: &Document) -> Vec<SemanticToken> {
        self.shader_cache(doc)
            .map(|_| shaders::semantic_tokens(doc))
            .unwrap_or_default()
    }
}

openidea_plugin::register_plugin!(
    Cocos,
    providers,
    indexing,
    syntax,
    hover,
    language_features,
    injections,
    diagnostics,
    semantic_tokens
);
