//! A small, tolerant lexer for Creator scripts. Only parse the current buffer on
//! the editor path. Cross-file lookups use sorted keys from background indexing.
use openidea_plugin::{
    Location, Range,
    indexing::{Anchor, Edges},
    providers::{CompletionItem, CompletionKind},
    text::position,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::LazyLock,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    resource_directories: Vec<String>,
    infer_bundle_directories: bool,
    component_base: String,
    component_calls: Vec<String>,
    resource_calls: Vec<String>,
    asset_calls: Vec<String>,
    bundle_calls: Vec<String>,
    class_decorator: String,
    field_decorator: String,
    lifecycle_methods: Vec<LifecycleMethod>,
    templates: HashMap<String, Templates>,
    completion_limit: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LifecycleMethod {
    name: String,
    detail: String,
    #[serde(default)]
    delta_time: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Templates {
    method: String,
    delta_time: String,
    fields: Vec<FieldTemplate>,
}

#[derive(Deserialize)]
struct FieldTemplate {
    label: String,
    body: String,
}

static SETTINGS: LazyLock<Settings> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../scripts.json")).expect("Invalid script settings")
});

#[derive(Default)]
pub struct Index {
    keys: BTreeMap<String, Vec<(String, Range)>>,
    files: HashMap<String, Vec<String>>,
}

fn under_root(path: &str) -> Option<(&str, &str)> {
    crate::config().asset_roots.iter().find_map(|root| {
        let root = root.trim_matches('/');
        let prefix = format!("{root}/");
        let start = if path.starts_with(&prefix) {
            0
        } else {
            path.find(&format!("/{prefix}"))? + 1
        };
        let body = &path[start + prefix.len()..];
        if body
            .split('/')
            .any(|part| crate::config().ignored_dirs.iter().any(|dir| dir == part))
        {
            return None;
        }
        Some((&path[start..], body))
    })
}

fn module_name(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if crate::config().script_extensions.iter().any(|s| s == ext) => stem,
        _ => path,
    }
}

fn resolve(path: &str, spec: &str) -> Option<String> {
    let mut parts = Vec::new();
    if spec.starts_with('.') {
        parts.extend(path.split('/'));
        parts.pop();
    }
    for part in spec.split('/') {
        match part {
            "." | "" => (),
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    let mut name = parts.join("/");
    if spec.ends_with('/') {
        name.push('/');
    }
    Some(name)
}

/// Map value imports to the exporting module. An alias such as LocalHero
/// cannot safely participate in a project-wide rename of the name Hero.
fn imports<'a>(tokens: &[Token<'a>]) -> BTreeMap<&'a str, (&'a str, &'a str)> {
    let mut imported = BTreeMap::new();
    for (i, _) in tokens.iter().enumerate() {
        if token(tokens, i) != "import" || token(tokens, i + 1) == "type" {
            continue;
        }
        let mut j = i + 1;
        let mut names = Vec::new();
        if token(tokens, j).starts_with(word) {
            names.push((token(tokens, j), "default"));
            j += 1;
            j += usize::from(token(tokens, j) == ",");
        }
        if token(tokens, j) == "{" {
            j += 1;
            while token(tokens, j).starts_with(word) {
                let type_only = token(tokens, j) == "type";
                j += usize::from(type_only);
                let original = token(tokens, j);
                j += 1;
                let local = if token(tokens, j) == "as" {
                    j += 2;
                    token(tokens, j - 1)
                } else {
                    original
                };
                if !type_only && !local.is_empty() {
                    names.push((local, original));
                }
                if token(tokens, j) != "," {
                    break;
                }
                j += 1;
            }
            if token(tokens, j) != "}" {
                continue;
            }
            j += 1;
        }
        if token(tokens, j) == "from"
            && let Some(spec) = tokens.get(j + 1).filter(|t| t.quoted)
        {
            for (local, original) in names {
                imported.insert(local, (spec.value, original));
            }
        }
    }
    imported
}

#[derive(Clone, Copy)]
struct Token<'a> {
    value: &'a str,
    start: usize,
    quoted: bool,
}

impl Token<'_> {
    fn end(self) -> usize {
        self.start + self.value.len()
    }
    fn range(self, source: &str) -> Range {
        Range::new(position(source, self.start), position(source, self.end()))
    }
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

fn lex(source: &str) -> Vec<Token<'_>> {
    lex_at(source, usize::MAX).unwrap_or_default()
}

// When offering class-body templates, exclude a cursor inside comments or
// strings, even when the opening delimiter is outside the short lookbehind.
fn lex_at(source: &str, cursor: usize) -> Option<Vec<Token<'_>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < source.len() {
        let rest = &source[i..];
        let ch = rest.chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if rest.starts_with("//") {
            let start = i;
            i += rest.find('\n').unwrap_or(rest.len());
            if start < cursor && cursor <= i {
                return None;
            }
            continue;
        }
        if let Some(comment) = rest.strip_prefix("/*") {
            let start = i;
            let end = comment.find("*/");
            i += end.map_or(rest.len(), |n| n + 4);
            if start < cursor && (cursor < i || (cursor == i && end.is_none())) {
                return None;
            }
            continue;
        }
        let quoted = matches!(ch, '\'' | '"' | '`');
        let start = i + usize::from(quoted);
        if quoted {
            i = start;
            let mut escaped = false;
            for c in source[start..].chars() {
                if !escaped && (c == ch || (ch != '`' && c == '\n')) {
                    break;
                }
                escaped = !escaped && c == '\\';
                i += c.len_utf8();
            }
            if start <= cursor && cursor <= i {
                return None;
            }
        } else if word(ch) {
            i += rest.find(|c| !word(c)).unwrap_or(rest.len());
        } else {
            i += ch.len_utf8();
        }
        out.push(Token {
            start,
            value: &source[start..i],
            quoted,
        });
        if quoted && source[i..].starts_with(ch) {
            i += 1;
        }
    }
    Some(out)
}

fn token<'a>(tokens: &[Token<'a>], i: usize) -> &'a str {
    tokens.get(i).filter(|t| !t.quoted).map_or("", |t| t.value)
}

fn after_group(tokens: &[Token], start: usize, open: &str, close: &str) -> usize {
    let mut depth = 0;
    for i in start..tokens.len() {
        let v = token(tokens, i);
        if v == open {
            depth += 1;
        }
        if v == close {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
    }
    tokens.len()
}

struct Class<'a> {
    name: Token<'a>,
    alias: Option<Token<'a>>,
    decorated: bool,
    component: bool,
    exported: bool,
    default_export: bool,
    start: usize,
    end: usize,
    members: Vec<(Token<'a>, CompletionKind)>,
}

fn classes<'a>(tokens: &[Token<'a>], source: &str) -> Vec<Class<'a>> {
    let mut classes = Vec::new();
    let mut alias = None;
    let mut decorated = false;
    let mut exported = false;
    let mut default_export = false;
    let mut i = 0;
    while i < tokens.len() {
        let current = token(tokens, i);
        if current == "@" {
            let mut j = i + 1;
            while token(tokens, j + 1) == "." {
                j += 2;
            }
            if token(tokens, j) == SETTINGS.class_decorator {
                decorated = true;
                if token(tokens, j + 1) == "(" {
                    alias = tokens.get(j + 2).filter(|t| t.quoted).copied();
                }
            }
            if token(tokens, j + 1) == "(" {
                i = after_group(tokens, j + 1, "(", ")");
                continue;
            }
        } else if current == "export" {
            exported = true;
            default_export = token(tokens, i + 1) == "default";
        } else if matches!(
            current,
            ";" | "function" | "const" | "let" | "var" | "interface" | "type" | "}"
        ) {
            exported = false;
            default_export = false;
            decorated = false;
            alias = None;
        }
        if token(tokens, i) != "class" || token(tokens, i + 1).is_empty() {
            i += 1;
            continue;
        }
        let name = tokens[i + 1];
        let mut component = false;
        while i < tokens.len() && token(tokens, i) != "{" {
            if token(tokens, i) == "extends" {
                let mut j = i + 1;
                while token(tokens, j + 1) == "." {
                    j += 2;
                }
                component = token(tokens, j) == SETTINGS.component_base;
            }
            i += 1;
        }
        if i == tokens.len() {
            break;
        }
        let mut class = Class {
            name,
            alias: alias.take(),
            decorated: std::mem::take(&mut decorated),
            component,
            exported: std::mem::take(&mut exported),
            default_export: std::mem::take(&mut default_export),
            start: tokens[i].start,
            end: usize::MAX,
            members: Vec::new(),
        };
        i += 1;
        let mut property = false;
        let mut declaration = true;
        while i < tokens.len() {
            let v = token(tokens, i);
            // Automatic semicolon insertion is common after initialized fields.
            if !declaration
                && source[tokens[i - 1].end()..tokens[i].start].contains('\n')
                && !matches!(
                    token(tokens, i - 1),
                    "=" | "." | ":" | "," | "|" | "&" | "<"
                )
            {
                declaration = true;
            }
            match v {
                "}" => {
                    class.end = tokens[i].start;
                    i += 1;
                    break;
                }
                "{" => {
                    i = after_group(tokens, i, "{", "}");
                    declaration = true;
                }
                "(" => i = after_group(tokens, i, "(", ")"),
                "@" => {
                    i += 1;
                    while token(tokens, i + 1) == "." {
                        i += 2;
                    }
                    property |= token(tokens, i) == SETTINGS.field_decorator;
                    i += 1;
                    declaration = true;
                }
                ";" => {
                    declaration = true;
                    property = false;
                    i += 1;
                }
                "public" | "private" | "protected" | "readonly" | "override" | "async"
                | "static" | "get" | "set" | "abstract" => i += 1,
                _ => {
                    let next = token(tokens, i + 1);
                    if declaration
                        && v.starts_with(word)
                        && matches!(next, "(" | "<" | ":" | "=" | "!" | "?" | ";")
                    {
                        let kind = if property {
                            CompletionKind::Property
                        } else if matches!(next, "(" | "<") {
                            CompletionKind::Method
                        } else {
                            CompletionKind::Field
                        };
                        class.members.push((tokens[i], kind));
                        property = false;
                    }
                    declaration = false;
                    i += 1;
                }
            }
        }
        classes.push(class);
    }
    classes
}

/// A script UUID identifies its Creator class, not an earlier helper in the
/// same file. Prefer a matching filename within the same declaration kind.
pub(super) fn component_range(path: &str, source: &str) -> Option<Range> {
    if source.len() > 2 * 1024 * 1024 || !source.contains("class") {
        return None;
    }
    let file = module_name(path.rsplit('/').next()?);
    classes(&lex(source), source)
        .into_iter()
        .filter(|c| c.decorated || c.component || c.exported || c.name.value == file)
        .min_by_key(|c| {
            (
                !c.component,
                !c.decorated,
                c.name.value != file,
                !c.default_export,
            )
        })
        .map(|c| c.name.range(source))
}

fn call_matches(tokens: &[Token], end: usize, names: &[String]) -> bool {
    names.iter().any(|name| {
        let mut i = end;
        for (part, name) in name.rsplit('.').enumerate() {
            if part > 0 {
                if i == 0 || token(tokens, i - 1) != "." {
                    return false;
                }
                i -= 1;
            }
            if i == 0 || token(tokens, i - 1) != name {
                return false;
            }
            i -= 1;
        }
        true
    })
}

fn context(tokens: &[Token], quoted: bool) -> Option<&'static str> {
    let n = tokens.len();
    let prev = |offset| n.checked_sub(offset).map_or("", |i| token(tokens, i));
    if !quoted {
        if prev(1) == "." && prev(2) == "this" {
            return Some("member");
        }
        if prev(1) == "@" || (prev(1) == "." && prev(3) == "@") {
            return Some("decorator");
        }
    }
    if quoted && (matches!(prev(1), "from" | "import") || (prev(1) == "(" && prev(2) == "import")) {
        return Some("module");
    }
    if prev(1) == "(" {
        if call_matches(tokens, n - 1, &SETTINGS.component_calls)
            || prev(2) == SETTINGS.field_decorator
        {
            return Some(if quoted { "registered" } else { "class" });
        }
        if quoted {
            if prev(2) == SETTINGS.class_decorator {
                return Some("registered");
            }
            if call_matches(tokens, n - 1, &SETTINGS.resource_calls) {
                return Some("resource");
            }
            if call_matches(tokens, n - 1, &SETTINGS.bundle_calls) {
                return Some("bundle");
            }
        }
    }
    // Decorator class arguments can be direct, arrays, or a nested type option.
    if !quoted {
        let arg = if prev(1) == "[" { 2 } else { 1 };
        if prev(arg) == "(" && prev(arg + 1) == SETTINGS.field_decorator {
            return Some("class");
        }
        if prev(arg) == ":" && prev(arg + 1) == "type" {
            for i in (n.saturating_sub(128)..n).rev() {
                match token(tokens, i) {
                    "{" if i > 1
                        && token(tokens, i - 1) == "("
                        && token(tokens, i - 2) == SETTINGS.field_decorator =>
                    {
                        return Some("class");
                    }
                    ";" | "}" => break,
                    _ => (),
                }
            }
        }
    }
    if quoted && prev(1) == ":" && n >= 2 && tokens[n - 2].value == "path" {
        for i in (n.saturating_sub(128)..n).rev() {
            match token(tokens, i) {
                "{" if i > 0
                    && token(tokens, i - 1) == "("
                    && call_matches(tokens, i - 1, &SETTINGS.asset_calls) =>
                {
                    return Some("asset");
                }
                ";" | "}" => break,
                _ => (),
            }
        }
    }
    None
}

fn declaration_templates(
    path: &str,
    source: &str,
    offset: usize,
    typed: &str,
    decorator: bool,
) -> Vec<CompletionItem> {
    if source.len() > 2 * 1024 * 1024
        || (!decorator && !source.contains(&SETTINGS.class_decorator))
        || !(SETTINGS.field_decorator.starts_with(typed)
            || (decorator && SETTINGS.class_decorator.starts_with(typed))
            || (!decorator
                && SETTINGS
                    .lifecycle_methods
                    .iter()
                    .any(|m| m.name.starts_with(typed))))
    {
        return vec![];
    }
    let Some(template) = path
        .rsplit_once('.')
        .and_then(|(_, ext)| SETTINGS.templates.get(ext))
    else {
        return vec![];
    };
    let Some(tokens) = lex_at(source, offset) else {
        return vec![];
    };
    let start = offset - typed.len();
    let mut end = tokens.partition_point(|t| t.start < start);
    if decorator {
        // Both @property and @_decorator.property replace just the typed name.
        let skip = if token(&tokens, end.wrapping_sub(1)) == "." {
            3
        } else {
            1
        };
        if end < skip || token(&tokens, end - skip) != "@" {
            return vec![];
        }
        end -= skip;
    }
    let class = classes(&tokens, source)
        .into_iter()
        .find(|c| c.start < start && start <= c.end);
    let first = class
        .as_ref()
        .map_or(0, |c| tokens.partition_point(|t| t.start <= c.start));
    let Some(body) = tokens.get(first..end) else {
        return vec![];
    };
    let mut depth = 0usize;
    for t in body.iter().filter(|t| !t.quoted) {
        match t.value {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            _ => (),
        }
    }
    if depth > 0 {
        return vec![];
    }
    let replace = Range::new(position(source, start), position(source, offset));
    let Some(class) = class else {
        if decorator && SETTINGS.class_decorator.starts_with(typed) {
            let mut item = CompletionItem::new(&SETTINGS.class_decorator, CompletionKind::Class);
            item.replace = Some(replace);
            return vec![item];
        }
        return vec![];
    };
    if !class.decorated {
        return vec![];
    }
    // Exclude initializers and continued expressions even at brace depth zero.
    if let Some(last) = body.last()
        && !(matches!(last.value, ";" | "}")
            || (!decorator && matches!(last.value, "public" | "protected" | "override"))
            || (source[last.end()..start].contains('\n')
                && (last.quoted || last.value.starts_with(word) || last.value == "]")
                && token(body, body.len().wrapping_sub(2)) != "@"))
    {
        return vec![];
    }
    let mut items = vec![];
    if !decorator {
        for m in &SETTINGS.lifecycle_methods {
            if !m.name.starts_with(typed)
                || class
                    .members
                    .iter()
                    .any(|(member, _)| member.value == m.name)
            {
                continue;
            }
            let mut item = CompletionItem::new(&m.name, CompletionKind::Method);
            item.snippet = true;
            item.replace = Some(replace);
            item.detail = Some(m.detail.clone());
            item.insert_text = template.method.replace("{name}", &m.name).replace(
                "{parameters}",
                if m.delta_time {
                    &template.delta_time
                } else {
                    ""
                },
            );
            items.push(item);
        }
    }
    if SETTINGS.field_decorator.starts_with(typed) && (decorator || !typed.is_empty()) {
        if decorator {
            let mut item = CompletionItem::new(&SETTINGS.field_decorator, CompletionKind::Property);
            item.replace = Some(replace);
            items.push(item);
        }
        for field in &template.fields {
            let label = field.label.replace("{name}", &SETTINGS.field_decorator);
            let mut item = CompletionItem::new(&label, CompletionKind::Snippet);
            item.snippet = true;
            item.replace = Some(replace);
            let prefix = if decorator { "" } else { "@" };
            let body = field.body.replace("{name}", &SETTINGS.field_decorator);
            item.insert_text = format!("{prefix}{body}");
            items.push(item);
        }
    }
    items.truncate(SETTINGS.completion_limit);
    items
}

fn key(path: &str, kind: &str, name: &str, class: Option<&Class>) -> Option<String> {
    Some(match kind {
        "member" => format!("member:{path}:{}:{name}", class?.name.value),
        "module" => format!("module:{}", resolve(path, module_name(name))?),
        "decorator" => return None,
        _ => format!("{kind}:{name}"),
    })
}

fn add_asset(edges: &mut Edges, relative: &str, body: &str, source: &str) {
    let mut add = |key| {
        edges.definitions.push(Anchor {
            key,
            range: Range::default(),
        })
    };
    if let Some(directory) = body.strip_suffix(&crate::config().metadata_suffix) {
        if let Ok(meta) = serde_json::from_str::<serde_json::Value>(source) {
            let data = &meta["userData"];
            if data["isBundle"] == true {
                let name = data["bundleName"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| directory.rsplit('/').next().unwrap());
                add(format!("bundle:{name}"));
            }
        }
        return;
    }
    let stem = |s: &str| {
        s.rfind('.')
            .filter(|&i| !s[i..].contains('/'))
            .unwrap_or(s.len())
    };
    add(format!("asset:{}", &body[..stem(body)]));
    if stem(body) != body.len() {
        add(format!("asset:{body}"));
    }
    add(format!("asset:{}", &relative[..stem(relative)]));
    for dir in &SETTINGS.resource_directories {
        if let Some(resource) = body.strip_prefix(dir).and_then(|s| s.strip_prefix('/')) {
            add(format!("resource:{}", &resource[..stem(resource)]));
        }
    }
}

fn script_edges(path: &str, source: &str) -> Edges {
    let mut edges = Edges::default();
    let module = module_name(path);
    edges.definitions.push(Anchor {
        key: format!("module:{module}"),
        range: Range::default(),
    });
    if let Some(folder) = module.strip_suffix("/index") {
        edges.definitions.push(Anchor {
            key: format!("module:{folder}"),
            range: Range::default(),
        });
    }
    let tokens = lex(source);
    let classes = classes(&tokens, source);
    let imported = imports(&tokens);
    // Both passes visit anchors in source order. Advance a UTF-16 cursor so
    // thousands of member references never rescan the full prefix per token.
    let mut cursor = 0;
    let mut pos = openidea_plugin::Position::default();
    let mut advance = |offset: usize| {
        if offset < cursor {
            cursor = 0;
            pos = openidea_plugin::Position::default();
        }
        let step = position(&source[cursor..offset], offset - cursor);
        pos.line += step.line;
        if step.line > 0 {
            pos.character = 0;
        }
        pos.character += step.character;
        cursor = offset;
        pos
    };
    let mut range = |t: Token| Range::new(advance(t.start), advance(t.end()));
    for class in &classes {
        let alias_range = class.alias.map(&mut range);
        let class_range = range(class.name);
        if class.exported || class.decorated || class.component {
            edges.definitions.push(Anchor {
                key: format!("class:{}", class.name.value),
                range: class_range,
            });
        }
        if class.exported {
            let name = if class.default_export {
                "default"
            } else {
                class.name.value
            };
            edges.definitions.push(Anchor {
                key: format!("export:{module}#{name}"),
                range: class_range,
            });
        }
        if class.decorated || class.component {
            // A registered string is independent of the TypeScript identifier.
            // Keep its rename range on the decorator when one is present.
            let registered = class.alias.unwrap_or(class.name);
            edges.definitions.push(Anchor {
                key: format!("registered:{}", registered.value),
                range: alias_range.unwrap_or(class_range),
            });
        }
        for (member, _) in &class.members {
            edges.definitions.push(Anchor {
                key: key(path, "member", member.value, Some(class)).unwrap(),
                range: range(*member),
            });
            if edges.definitions.len() >= 4096 {
                break;
            }
        }
        if edges.definitions.len() >= 4096 {
            break;
        }
    }
    edges.definitions.truncate(4096);
    for (i, &t) in tokens.iter().enumerate() {
        if t.value.is_empty() || !(t.quoted || t.value.starts_with(word)) {
            continue;
        }
        let Some(kind) = context(&tokens[..i], t.quoted) else {
            continue;
        };
        if kind == "registered" && i >= 2 && token(&tokens, i - 2) == SETTINGS.class_decorator {
            continue;
        }
        if kind == "class" && imported.contains_key(t.value) {
            continue;
        }
        let class = (kind == "member")
            .then(|| {
                let index = classes.partition_point(|c| c.end < t.start);
                classes.get(index).filter(|c| c.start <= t.start)
            })
            .flatten();
        if let Some(key) = key(path, kind, t.value, class) {
            edges.references.push(Anchor {
                key,
                range: range(t),
            });
            if edges.references.len() >= 4096 {
                break;
            }
        }
    }
    edges
}

impl Index {
    pub fn update(&mut self, path: &str, source: &str) -> Edges {
        let normalized = path.replace('\\', "/");
        let Some((relative, body)) = under_root(&normalized) else {
            return Edges::default();
        };
        let edges = if module_name(body) != body {
            script_edges(relative, source)
        } else {
            let mut edges = Edges::default();
            add_asset(&mut edges, relative, body, source);
            edges
        };
        self.remove(path);
        let mut keys = Vec::new();
        for anchor in &edges.definitions {
            if anchor.key.starts_with("member:") {
                continue;
            }
            self.keys
                .entry(anchor.key.clone())
                .or_default()
                .push((path.into(), anchor.range));
            keys.push(anchor.key.clone());
        }
        if SETTINGS.infer_bundle_directories
            && !body.ends_with(&crate::config().metadata_suffix)
            && module_name(body) == body
            && let Some((folder, _)) = body.split_once('/')
        {
            // Inferred folders are suggestions only. A real metadata entry
            // always wins, and the host must not see every file as a bundle.
            let key = format!("inferred:{folder}");
            self.keys
                .entry(key.clone())
                .or_default()
                .push((path.into(), Range::default()));
            keys.push(key);
        }
        self.files.insert(path.into(), keys);
        edges
    }

    pub fn remove(&mut self, path: &str) {
        if let Some(old) = self.files.remove(path) {
            for key in old {
                if let Some(values) = self.keys.get_mut(&key) {
                    values.retain(|(p, _)| p != path);
                    if values.is_empty() {
                        self.keys.remove(&key);
                    }
                }
            }
        }
    }

    fn imported(
        &self,
        relative: &str,
        (spec, name): (&str, &str),
    ) -> Option<&Vec<(String, Range)>> {
        let module = resolve(relative, module_name(spec))?;
        self.keys
            .get(&format!("export:{module}#{name}"))
            .or_else(|| self.keys.get(&format!("export:{module}/index#{name}")))
    }

    pub fn complete(&self, path: &str, source: &str, offset: usize) -> Vec<CompletionItem> {
        let normalized = path.replace('\\', "/");
        let Some((relative, _)) = under_root(&normalized) else {
            return vec![];
        };
        let Some(before) = source.get(..offset) else {
            return vec![];
        };
        // Bound lookbehind even in generated scripts. Only a member request
        // needs the class body, which can extend past the cursor.
        let mut start = before.ceil_char_boundary(before.len().saturating_sub(4096));
        if start > 0
            && let Some(line) = before[start..].find('\n')
        {
            start += line + 1;
        }
        let mut tokens = lex(&before[start..]);
        let mut typed = "";
        let mut quoted = false;
        if let Some(last) = tokens
            .last()
            .copied()
            .filter(|t| start + t.end() == offset && (t.quoted || t.value.starts_with(word)))
        {
            typed = last.value;
            quoted = last.quoted;
            tokens.pop();
        }
        let kind = match context(&tokens, quoted) {
            Some("decorator") => return declaration_templates(path, source, offset, typed, true),
            Some(kind) => kind,
            None if !quoted => return declaration_templates(path, source, offset, typed, false),
            None => return vec![],
        };
        let replace = Range::new(
            position(source, offset - typed.len()),
            position(source, offset),
        );
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |name: &str, icon| {
            if name.starts_with(typed) && seen.insert(name.to_owned()) {
                let mut item = CompletionItem::new(name, icon);
                item.replace = Some(replace);
                items.push(item);
            }
            items.len() >= SETTINGS.completion_limit
        };
        if kind == "member" {
            for c in classes(&lex(source), source) {
                if c.start <= offset && offset <= c.end {
                    for (member, icon) in c.members {
                        if push(member.value, icon) {
                            break;
                        }
                    }
                    break;
                }
            }
        } else {
            if kind == "class" {
                let imported = if start == 0 {
                    imports(&tokens)
                } else {
                    imports(&lex(&source[..source.floor_char_boundary(4096)]))
                };
                for (local, binding) in imported {
                    if local.starts_with(typed)
                        && self.imported(relative, binding).is_some()
                        && push(local, CompletionKind::Class)
                    {
                        return items;
                    }
                }
            }
            let (folder, prefix) = if kind == "module" && typed.starts_with('.') {
                let folder = typed
                    .rsplit_once('/')
                    .map_or("./".to_string(), |(d, _)| format!("{d}/"));
                let Some(prefix) = resolve(relative, &folder) else {
                    return vec![];
                };
                (folder, prefix)
            } else {
                (String::new(), String::new())
            };
            let query = format!("{kind}:{prefix}");
            let suffix = typed.strip_prefix(&folder).unwrap_or_default();
            let from = format!("{query}{suffix}");
            for (k, _) in self.keys.range(from.clone()..) {
                if !k.starts_with(&from) {
                    break;
                }
                let icon = match kind {
                    "class" | "registered" => CompletionKind::Class,
                    "bundle" => CompletionKind::Folder,
                    _ => CompletionKind::File,
                };
                if push(&format!("{folder}{}", &k[query.len()..]), icon) {
                    return items;
                }
            }
            if kind == "bundle" && SETTINGS.infer_bundle_directories {
                let from = format!("inferred:{typed}");
                for (key, _) in self.keys.range(from.clone()..) {
                    if !key.starts_with(&from)
                        || push(&key["inferred:".len()..], CompletionKind::Folder)
                    {
                        break;
                    }
                }
            }
        }
        items
    }

    pub fn definition(&self, path: &str, source: &str, offset: usize) -> Vec<Location> {
        let normalized = path.replace('\\', "/");
        let Some((relative, _)) = under_root(&normalized) else {
            return vec![];
        };
        let tokens = lex(source);
        for (i, &t) in tokens.iter().enumerate() {
            if !(t.start <= offset && offset <= t.end()) {
                continue;
            }
            let Some(kind) = context(&tokens[..i], t.quoted) else {
                continue;
            };
            if kind == "member" {
                return classes(&tokens, source)
                    .into_iter()
                    .filter(|c| c.start <= offset && offset <= c.end)
                    .flat_map(|c| c.members)
                    .filter(|(member, _)| member.value == t.value)
                    .map(|(member, _)| Location {
                        path: path.to_string(),
                        range: member.range(source),
                    })
                    .collect();
            }
            if kind == "registered" && i >= 2 && token(&tokens, i - 2) == SETTINGS.class_decorator {
                return classes(&tokens, source)
                    .into_iter()
                    .filter(|class| class.alias.is_some_and(|a| a.start == t.start))
                    .map(|class| Location {
                        path: path.into(),
                        range: class.name.range(source),
                    })
                    .collect();
            }
            let targets = if kind == "class"
                && let Some(binding) = imports(&tokens).get(t.value)
            {
                self.imported(relative, *binding)
            } else {
                key(relative, kind, t.value, None).and_then(|k| self.keys.get(&k))
            };
            if let Some(targets) = targets {
                return targets
                    .iter()
                    .take(SETTINGS.completion_limit)
                    .map(|(p, r)| Location {
                        path: p.clone(),
                        range: *r,
                    })
                    .collect();
            }
            if kind == "bundle"
                && SETTINGS.infer_bundle_directories
                && let Some(values) = self.keys.get(&format!("inferred:{}", t.value))
                && let Some((path, range)) = values.iter().min_by(|a, b| a.0.cmp(&b.0))
            {
                return vec![Location {
                    path: path.clone(),
                    range: *range,
                }];
            }
        }
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FILE: &str = "D:/Sample/assets/ui/View.ts";

    #[test]
    fn component_members_and_utf16_anchors() {
        let mut index = Index::default();
        let source = "@ccclass('Avatar') export class Player extends Component {\n/*👋*/ @property({type: Node}) public face!: Node;\nrun() { this.face; }\n}\nclass Enemy { face = 0; }";
        let edges = index.update(FILE, source);
        let pos = source.find("this.face").unwrap() + 6;
        let targets = index.definition(FILE, source, pos);
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0].range.start,
            position(source, source.find("face!").unwrap())
        );
        assert_eq!(
            edges.references.last().unwrap().key,
            "member:assets/ui/View.ts:Player:face"
        );
        assert!(
            edges
                .definitions
                .iter()
                .any(|d| d.key == edges.references.last().unwrap().key)
        );
        let items = index.complete(FILE, source, pos);
        assert_eq!(items[0].label, "face");
        assert_eq!(items[0].kind, Some(CompletionKind::Property));
        assert_eq!(index.complete(FILE, source, pos - 1).len(), 2);
        assert_eq!(index.complete(FILE, "@cc", 3)[0].label, "ccclass");
        for call in [
            "getComponent(Play",
            "getComponentInChildren('Av",
            "@property([Play",
            "@property({type: Play",
        ] {
            assert_eq!(index.complete(FILE, call, call.len()).len(), 1);
        }
        let query = "node.getComponent(Player)";
        assert_eq!(index.definition(FILE, query, query.len() - 3)[0].path, FILE);
        index.remove(FILE);
        assert!(index.definition(FILE, query, query.len() - 3).is_empty());
    }

    #[test]
    fn path_completion_replaces_the_whole_specifier() {
        let mut index = Index::default();
        let target = "D:/Sample/assets/models/Hero.ts";
        index.update(target, "export class Hero {}");
        let query = "import {Hero} from '../models/He";
        let item = &index.complete(FILE, query, query.len())[0];
        assert_eq!(item.insert_text, "../models/Hero");
        assert_eq!(
            item.replace.unwrap().start,
            position(query, query.find("..").unwrap())
        );
        for spec in ["../models/Hero", "assets/models/Hero", "../models/Hero.js"] {
            let query = format!("import '{spec}';");
            assert_eq!(
                index.definition(FILE, &query, query.len() - 4)[0].path,
                target
            );
        }
        assert_eq!(
            resolve("assets/ui/View.ts", "./Hero").unwrap(),
            "assets/ui/Hero"
        );
        assert!(resolve("assets/ui/View.ts", "../../../Elsewhere").is_none());
    }

    #[test]
    fn lifecycle_templates_are_local_typed_and_deduplicated() {
        let index = Index::default();
        let source = "@ccclass('Hero') export class Hero extends Component {\n  protected onLoad() {}\n  \n  onDestroy() {}\n}";
        let caret = source.find("  \n").unwrap() + 2;
        let items = index.complete(FILE, source, caret);
        let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(
            labels,
            ["onEnable", "start", "update", "lateUpdate", "onDisable"]
        );
        assert!(
            items
                .iter()
                .all(|i| i.snippet && i.insert_text.contains("$0"))
        );
        assert!(items[2].insert_text.starts_with("update(dt: number): void"));
        let partial =
            "@_decorator.ccclass('UI') export class UI extends cc.Component {\n  protected lateU";
        let items = index.complete(FILE, partial, partial.len());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "lateUpdate");
        assert_eq!(items[0].replace.unwrap().start.character, 12);
        let js = "@ccclass('Hero') export class Hero extends Component { up";
        let items = index.complete("D:/Sample/assets/View.js", js, js.len());
        assert_eq!(items.len(), 1);
        assert!(items[0].insert_text.starts_with("update(dt) {"));
        assert!(!items[0].insert_text.contains(':'));
    }

    #[test]
    fn property_templates_do_not_escape_the_decorated_class_body() {
        let index = Index::default();
        for prefix in ["@pro", "@_decorator.pro", "pro"] {
            let source = format!("@ccclass('Hero') class Hero {{\n    {prefix}");
            let items = index.complete(FILE, &source, source.len());
            let reference = items
                .iter()
                .find(|i| i.label == "property (reference)")
                .unwrap();
            assert!(reference.snippet);
            assert_eq!(
                reference.insert_text.starts_with('@'),
                !prefix.starts_with('@')
            );
            assert!(reference.insert_text.contains("$1 | null"));
        }
        for source in [
            "up",
            "@pro",
            "class Helper { on",
            "class Helper extends Component { @pro",
            "@ccclass('Hero') class Hero { run() { on",
            "@ccclass('Hero') class Hero { run() { @pro",
            "@ccclass('Hero') class Hero { config = { on",
            "@ccclass('Hero') class Hero { value =\n up",
            "@ccclass('Hero') class Hero { @property({\n on",
            "@ccclass('Hero') class Hero { // on",
            "@ccclass('Hero') class Hero { /*\n    ",
            "@ccclass('Hero') class Hero { value = 'on",
            "@ccclass('Hero') class Hero { onLoad() {}\n onL",
            "@ccclass('Hero') class Hero {} class Other { on",
        ] {
            assert!(
                index.complete(FILE, source, source.len()).is_empty(),
                "{source}"
            );
        }
    }

    #[test]
    fn import_bindings_prefer_their_module_and_keep_aliases_separate() {
        let mut index = Index::default();
        let target = "D:/Sample/assets/models/Hero.ts";
        index.update(
            target,
            "@ccclass('Avatar') export class Hero extends Component {}",
        );
        index.update(
            "D:/Sample/assets/models/Other.ts",
            "export class Hero extends Component {}",
        );
        let default = "D:/Sample/assets/ui/guest/index.js";
        index.update(default, "export default class Guest extends Component {}");
        for (import, name, expected) in [
            (
                "import {Hero as LocalHero} from '../models/Hero.js';",
                "LocalHero",
                target,
            ),
            ("import {Hero} from '../models/Hero';", "Hero", target),
            ("import Visitor from './guest';", "Visitor", default),
        ] {
            let query = format!("{import}\nnode.getComponent({name}");
            let items = index.complete(FILE, &query, query.len());
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].label, name);
            let locations = index.definition(FILE, &query, query.len() - 1);
            assert_eq!(locations.len(), 1);
            assert_eq!(locations[0].path, expected);
        }
        let query = "getComponent(Av";
        assert!(index.complete(FILE, query, query.len()).is_empty());
        let query = "getComponent('Av";
        assert_eq!(index.complete(FILE, query, query.len())[0].label, "Avatar");
        let query = "getComponent('Avatar')";
        assert_eq!(
            index.definition(FILE, query, query.len() - 3)[0].path,
            target
        );
        let entries = index.update(FILE, "class Hidden {}");
        assert!(!entries.definitions.iter().any(|a| a.key == "class:Hidden"));
    }

    #[test]
    fn asset_and_bundle_calls() {
        let mut index = Index::default();
        let path = "D:/Sample/assets/resources/icons/Badge.png";
        let anchors = index.update(path, "");
        let meta = "D:/Sample/assets/levels.meta";
        index.update(
            meta,
            r#"{"userData":{"isBundle":true,"bundleName":"worlds"}}"#,
        );
        for query in [
            "resources.load('icons/Badge",
            "assetManager.loadAny({\npath: \"resources/icons/Badge",
        ] {
            assert_eq!(index.definition(FILE, query, query.len() - 1)[0].path, path);
            let key = &index.update(FILE, query).references[0].key;
            assert!(anchors.definitions.iter().any(|a| &a.key == key));
            assert!(!index.complete(FILE, query, query.len()).is_empty());
        }
        let query = "assetManager.loadBundle('worlds";
        index.update("D:/Sample/assets/worlds/a.prefab", "");
        index.update("D:/Sample/assets/worlds/b.scene", "");
        assert_eq!(index.definition(FILE, query, query.len() - 1).len(), 1);
        assert_eq!(index.definition(FILE, query, query.len() - 1)[0].path, meta);
        let query = "assetManager.loadBundle('resources";
        assert!(index.complete(FILE, query, query.len()).is_empty());
        assert!(
            index
                .update("D:/Sample/library/Cache.ts", "class Cache {}")
                .definitions
                .is_empty()
        );
    }
}
