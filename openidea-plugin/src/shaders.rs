//! CCEffect/YAML and CCProgram/GLSL boundaries follow the Cocos Effect
//! TextMate grammars. See THIRD_PARTY_NOTICES.md for attribution.
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    ops::Range as Span,
    sync::{Arc, LazyLock},
};

use openidea_plugin::{
    Diagnostic, Location, Position, Range, Severity,
    hover::Hover,
    indexing::{Anchor, Edges},
    language_features::{
        DocumentSymbol, Injection, Parameter, ParameterLabel, Signature, SignatureHelp,
    },
    providers::{CompletionItem, CompletionKind, Document},
    semantic_tokens::{SemanticToken, TokenKind},
    syntax::{self, Fold, Highlight as H, Symbol, SymbolKind, SyntaxProvider, Token},
    text,
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    chunk_extensions: Vec<String>,
    include_roots: Vec<String>,
    include_prefixes: Vec<String>,
    program_fields: Vec<String>,
    max_include_files: usize,
    max_signatures: usize,
    effect_keys: Vec<String>,
    keywords: HashSet<String>,
    types: HashSet<String>,
    builtins: Vec<String>,
    max_completions: usize,
}

static CONFIG: LazyLock<Config> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../shaders.json")).expect("Invalid shader configuration")
});

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Chunk,
    Program,
    Function,
    Uniform,
    Keyword,
}

struct Entry {
    name: String,
    label: String,
    kind: Kind,
    target: Option<Location>,
    scope: Option<Span<usize>>,
}

static BUILTINS: LazyLock<Vec<Entry>> = LazyLock::new(|| {
    let mut entries: Vec<_> = CONFIG
        .builtins
        .iter()
        .filter_map(|label| {
            let name = label.split_once('(')?.0.split_whitespace().last()?;
            Some(Entry {
                name: name.into(),
                label: label.clone(),
                kind: Kind::Function,
                target: None,
                scope: None,
            })
        })
        .collect();
    for name in ["CCEffect", "CCProgram"].into_iter().chain(
        CONFIG
            .include_prefixes
            .iter()
            .chain(&CONFIG.effect_keys)
            .map(String::as_str),
    ) {
        entries.push(Entry {
            name: name.into(),
            label: name.into(),
            kind: Kind::Keyword,
            target: None,
            scope: None,
        });
    }
    entries
});

// Bound the editor response and the WASM allocation even on generated inputs.
const MAX_SYMBOLS: usize = 4096;
const MAX_TOKENS: usize = 65536;

fn identifier(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
fn path_char(c: char) -> bool {
    identifier(c) || matches!(c, '/' | '.' | '-')
}

fn lex(source: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut yaml = false;
    let mut program_name = false;
    while i < source.len() && tokens.len() < MAX_TOKENS {
        let start = i;
        let tail = &source[i..];
        let c = tail.as_bytes()[0];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let kind =
            if tail.starts_with("//") || (yaml && c == b'#') {
                i += tail.find('\n').unwrap_or(tail.len());
                H::Comment
            } else if let Some(comment) = tail.strip_prefix("/*") {
                i += comment.find("*/").map_or(tail.len(), |n| n + 4);
                H::Comment
            } else if c == b'"' || c == b'\'' {
                i += 1;
                let mut escaped = false;
                while let Some(&b) = source.as_bytes().get(i) {
                    if b == b'\n' {
                        break;
                    }
                    i += 1;
                    if !escaped && b == c {
                        break;
                    }
                    escaped = !escaped && b == b'\\';
                }
                H::String
            } else if tail.starts_with("}%") || tail.starts_with("%}") {
                yaml = false;
                program_name = false;
                i += 2;
                H::Tag
            } else if tail.starts_with("%{") {
                program_name = false;
                i += 2;
                H::Tag
            } else if c == b'#' {
                i += 1;
                while source
                    .as_bytes()
                    .get(i)
                    .is_some_and(|&b| identifier(b as char) || b == b'-')
                {
                    i += 1
                }
                H::Macro
            } else if c.is_ascii_digit()
                || (c == b'.' && tail.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
            {
                i += 1;
                while let Some(&b) = source.as_bytes().get(i) {
                    if !(b.is_ascii_alphanumeric()
                        || b == b'.'
                        || (matches!(b, b'+' | b'-')
                            && matches!(source.as_bytes()[i - 1], b'e' | b'E')))
                    {
                        break;
                    }
                    i += 1;
                }
                H::Number
            } else if identifier(c as char) {
                i += 1;
                while source.as_bytes().get(i).is_some_and(|&b| {
                    identifier(b as char) || ((program_name || yaml) && b == b'-')
                }) {
                    i += 1
                }
                let word = &source[start..i];
                match word {
                    "CCEffect" => {
                        yaml = true;
                        H::Keyword
                    }
                    "CCProgram" => {
                        yaml = false;
                        program_name = true;
                        H::Keyword
                    }
                    _ if program_name => {
                        program_name = false;
                        H::Namespace
                    }
                    "true" | "false" | "null" => H::Constant,
                    _ if yaml => {
                        if source[i..].trim_start().starts_with(':') {
                            H::Property
                        } else {
                            H::Atom
                        }
                    }
                    _ if CONFIG.types.contains(word) => H::Type,
                    _ if CONFIG.keywords.contains(word) => H::Keyword,
                    _ if source[i..].trim_start().starts_with('(') => H::FunctionCall,
                    _ => H::Variable,
                }
            } else {
                i += tail.chars().next().unwrap().len_utf8();
                if b"+-*/=!<>|&".contains(&c) {
                    H::Operator
                } else {
                    H::Punctuation
                }
            };
        tokens.push(Token {
            range: start..i,
            kind,
        });
    }
    tokens
}

#[derive(Default)]
struct Parsed {
    symbols: Vec<Symbol>,
    sections: Vec<(Span<usize>, &'static str)>,
    errors: Vec<(Span<usize>, &'static str)>,
    references: Vec<(Span<usize>, &'static str)>,
    comments: Vec<Span<usize>>,
}

fn parse(source: &str) -> Parsed {
    let tokens = lex(source);
    let code: Vec<_> = tokens.iter().filter(|t| t.kind != H::Comment).collect();
    let word = |i: usize| code.get(i).map_or("", |t| &source[t.range.clone()]);
    let mut out = Parsed {
        comments: tokens
            .iter()
            .filter(|t| t.kind == H::Comment)
            .map(|t| t.range.clone())
            .collect(),
        ..Default::default()
    };
    let mut section = None;
    let mut depth = 0usize;
    let mut uniform_depth = None;
    let mut function: Option<usize> = None;
    for (i, t) in code.iter().enumerate() {
        if out.symbols.len() >= MAX_SYMBOLS || out.errors.len() >= 128 {
            break;
        }
        let name = word(i);
        let next = word(i + 1);
        let prev = word(i.wrapping_sub(1));
        let mut declare = |j: usize, kind: SymbolKind, detail: String, parent: Option<usize>| {
            let index = out.symbols.len();
            out.symbols.push(Symbol {
                name: word(j).to_string(),
                kind,
                detail: Some(detail),
                range: t.range.start..code[j].range.end,
                name_range: code[j].range.clone(),
                parent,
            });
            index
        };
        match name {
            "CCEffect" | "CCProgram" => {
                let program = name == "CCProgram";
                let j = i + usize::from(program);
                if (program && code.get(j).is_none_or(|n| n.kind != H::Namespace))
                    || word(j + 1) != "%{"
                {
                    out.errors
                        .push((t.range.clone(), "Expected a block header ending in %{."));
                    continue;
                }
                if section.is_some() {
                    out.errors
                        .push((t.range.clone(), "Previous effect block is not closed."))
                }
                let index = declare(
                    j,
                    SymbolKind::Module,
                    source[t.range.start..code[j].range.end].into(),
                    None,
                );
                section = Some((
                    index,
                    code[j + 1].range.end,
                    if program { "glsl" } else { "yaml" },
                ));
                depth = 0;
                uniform_depth = None;
                function = None;
            }
            "}%" | "%}" => {
                if let Some((index, start, lang)) = section.take() {
                    out.symbols[index].range.end = t.range.end;
                    if start < t.range.start {
                        out.sections.push((start..t.range.start, lang))
                    }
                } else {
                    out.errors
                        .push((t.range.clone(), "Unexpected effect block terminator."))
                }
            }
            _ if section.is_some_and(|(_, _, lang)| lang == "yaml") => {
                if CONFIG.program_fields.iter().any(|f| f == name)
                    && next == ":"
                    && let Some(target) = code.get(i + 2)
                    && matches!(target.kind, H::Atom | H::Property)
                {
                    out.references.push((target.range.clone(), "program"));
                }
            }
            "{" => depth += 1,
            "}" => {
                if uniform_depth == Some(depth) {
                    uniform_depth = None
                }
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(index) = function.take()
                {
                    out.symbols[index].range.end = t.range.end
                }
            }
            _ if CONFIG.include_prefixes.iter().any(|p| p == name) => {
                let tail = source[t.range.end..].trim_start_matches([' ', '\t']);
                if let Some(rest) = tail.strip_prefix(['<', '"'])
                    && let Some(end) = rest.find(['>', '"', '\n'])
                    && !rest[..end].is_empty()
                    && !rest[end..].starts_with('\n')
                {
                    let start = source.len() - rest.len();
                    out.references.push((start..start + end, "chunk"));
                }
            }
            _ if depth == 0
                && t.kind == H::FunctionCall
                && i > 0
                && matches!(code[i - 1].kind, H::Type | H::Variable) =>
            {
                if let Some(j) =
                    (i + 1..code.len().min(i + 256)).find(|&j| matches!(word(j), ")" | "{" | ";"))
                    && word(j) == ")"
                    && matches!(word(j + 1), "{" | ";")
                {
                    let span = code[i - 1].range.start..code[j].range.end;
                    let index = declare(
                        i,
                        SymbolKind::Function,
                        source[span.clone()]
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" "),
                        section.map(|s| s.0),
                    );
                    out.symbols[index].range = span;
                    if word(j + 1) == "{" {
                        function = Some(index)
                    }
                }
            }
            _ if t.kind == H::Variable
                && i > 0
                && (prev == "uniform"
                    || (i >= 2 && word(i - 2) == "uniform")
                    || (i >= 3 && word(i - 3) == "uniform")
                    || uniform_depth == Some(depth)) =>
            {
                if next == "{" {
                    uniform_depth = Some(depth + 1)
                } else if matches!(next, ";" | "[" | ",")
                    && matches!(code[i - 1].kind, H::Type | H::Variable)
                {
                    declare(
                        i,
                        SymbolKind::Variable,
                        format!("uniform {prev} {name}"),
                        section.map(|s| s.0),
                    );
                }
            }
            _ => {}
        }
    }
    if let Some((index, start, lang)) = section {
        let symbol = &mut out.symbols[index];
        symbol.range.end = source.len();
        if start < source.len() {
            out.sections.push((start..source.len(), lang))
        }
        if tokens.len() < MAX_TOKENS {
            out.errors.push((
                symbol.name_range.clone(),
                "Unclosed effect block. Expected }% or %}.",
            ))
        }
    }
    out
}

struct Lines<'a> {
    source: &'a str,
    starts: Vec<usize>,
    ascii: bool,
}
impl<'a> Lines<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            ascii: source.is_ascii(),
            starts: std::iter::once(0)
                .chain(source.match_indices('\n').map(|(i, _)| i + 1))
                .collect(),
        }
    }
    fn pos(&self, at: usize) -> Position {
        let line = self.starts.partition_point(|&n| n <= at) - 1;
        let start = self.starts[line];
        let units = if self.ascii {
            at - start
        } else {
            self.source[start..at].encode_utf16().count()
        };
        Position::new(line as u32, units as u32)
    }
    fn range(&self, r: Span<usize>) -> Range {
        Range::new(self.pos(r.start), self.pos(r.end))
    }
}

impl SyntaxProvider for crate::Cocos {
    fn highlights(&mut self, _language: &str, source: &str) -> Vec<Token> {
        if !self.has_project() {
            return vec![];
        }
        lex(source)
    }
    fn outline(&mut self, _language: &str, source: &str) -> Vec<Symbol> {
        if !self.has_project() {
            return vec![];
        }
        parse(source).symbols
    }
    fn folding(&mut self, _language: &str, source: &str) -> Vec<Fold> {
        if !self.has_project() {
            return vec![];
        }
        let skip: Vec<_> = lex(source)
            .into_iter()
            .filter(|t| matches!(t.kind, H::Comment | H::String))
            .map(|t| t.range)
            .collect();
        syntax::bracket_folds(source, b'{', b'}', &skip)
            .into_iter()
            .take(MAX_SYMBOLS)
            .collect()
    }
}

pub fn document_symbols(doc: &Document) -> Vec<DocumentSymbol> {
    let lines = Lines::new(&doc.text);
    parse(&doc.text)
        .symbols
        .into_iter()
        .map(|s| DocumentSymbol {
            name: s.name,
            detail: s.detail.unwrap_or_default(),
            kind: s.kind.name().into(),
            range: lines.range(s.range),
            selection_range: lines.range(s.name_range),
            parent: s.parent.map(|p| p as u32),
        })
        .collect()
}

pub fn semantic_tokens(doc: &Document) -> Vec<SemanticToken> {
    let lines = Lines::new(&doc.text);
    parse(&doc.text)
        .symbols
        .into_iter()
        .map(|s| {
            SemanticToken::new(
                lines.range(s.name_range),
                match s.kind {
                    SymbolKind::Module => TokenKind::Namespace,
                    SymbolKind::Function => TokenKind::Function,
                    _ => TokenKind::Variable,
                },
            )
        })
        .collect()
}

pub fn diagnostics(doc: &Document) -> Vec<Diagnostic> {
    let lines = Lines::new(&doc.text);
    parse(&doc.text)
        .errors
        .into_iter()
        .map(|(r, m)| Diagnostic::new(lines.range(r), Severity::Error, m))
        .collect()
}

pub fn injections(doc: &Document) -> Vec<Injection> {
    let lines = Lines::new(&doc.text);
    parse(&doc.text)
        .sections
        .into_iter()
        .map(|(span, language)| Injection {
            range: lines.range(span),
            language: language.into(),
        })
        .collect()
}

type Names = BTreeMap<String, Vec<Arc<Entry>>>;

#[derive(Default)]
pub struct Index {
    files: BTreeMap<String, File>,
    symbols: Names,
    chunks: Names,
    active: RefCell<Option<(String, String, Arc<File>)>>,
}

#[derive(Default)]
struct File {
    path: String,
    entries: Vec<Arc<Entry>>,
    programs: BTreeMap<String, Span<usize>>,
    includes: Vec<(usize, String)>,
    comments: Vec<Span<usize>>,
}

impl File {
    fn parse(path: &str, source: &str, mut edges: Option<&mut Edges>) -> Self {
        let parsed = parse(source);
        let lines = Lines::new(source);
        let mut file = Self {
            path: path.into(),
            comments: parsed.comments,
            ..Self::default()
        };
        let mut add = |name: &str,
                       label: String,
                       kind: Kind,
                       scope: Option<Span<usize>>,
                       range: Range,
                       key: String| {
            if let Some(out) = edges.as_deref_mut() {
                out.definitions.push(Anchor { key, range });
            }
            file.entries.push(Arc::new(Entry {
                name: name.into(),
                label,
                kind,
                scope,
                target: Some(Location {
                    path: path.into(),
                    range,
                }),
            }));
        };
        let mut count = 0;
        if let Some((stem, ext)) = path.rsplit_once('.')
            && CONFIG.chunk_extensions.iter().any(|x| x == ext)
        {
            let name = CONFIG
                .include_roots
                .iter()
                .find_map(|p| {
                    stem.strip_prefix(p)
                        .or_else(|| stem.rsplit_once(&format!("/{p}")).map(|(_, tail)| tail))
                })
                .unwrap_or_else(|| stem.rsplit('/').next().unwrap_or(stem));
            for key in std::iter::once(name).chain(name.rsplit_once('/').map(|(_, leaf)| leaf)) {
                let prefix = CONFIG.include_prefixes.first().map_or("", String::as_str);
                add(
                    key,
                    format!("{prefix} <{key}>"),
                    Kind::Chunk,
                    None,
                    Range::default(),
                    format!("shader:chunk:{key}"),
                );
                count += 1;
            }
        }
        for symbol in &parsed.symbols {
            let (kind, key) = match symbol.kind {
                SymbolKind::Module if symbol.name != "CCEffect" => (Kind::Program, "program"),
                SymbolKind::Function => (Kind::Function, "function"),
                SymbolKind::Variable => (Kind::Uniform, "uniform"),
                _ => continue,
            };
            if count >= MAX_SYMBOLS {
                break;
            }
            let program = if kind == Kind::Program {
                file.programs
                    .insert(symbol.name.clone(), symbol.range.clone());
                Some(symbol)
            } else {
                symbol.parent.and_then(|p| parsed.symbols.get(p))
            };
            let owner = program.map_or("", |p| p.name.as_str());
            let anchor = if kind == Kind::Program {
                format!("shader:program:{path}#{}", symbol.name)
            } else {
                format!("shader:{key}:{path}:{owner}#{}", symbol.name)
            };
            add(
                &symbol.name,
                symbol.detail.clone().unwrap_or_default(),
                kind,
                program.map(|p| p.range.clone()),
                lines.range(symbol.name_range.clone()),
                anchor,
            );
            count += 1;
        }
        for (span, key) in parsed.references.into_iter().take(MAX_SYMBOLS) {
            let name = &source[span.clone()];
            // An include can also refer to a named program in this effect.
            let program = key == "program" || file.program(name).is_some();
            if key == "chunk" {
                file.includes.push((span.start, name.into()));
            }
            if let Some(out) = edges.as_deref_mut()
                && out.definitions.len() + out.references.len() < MAX_SYMBOLS
            {
                let key = if program {
                    format!("shader:program:{path}#{name}")
                } else {
                    format!("shader:chunk:{name}")
                };
                out.references.push(Anchor {
                    key,
                    range: lines.range(span),
                });
            }
        }
        file
    }

    fn program(&self, name: &str) -> Option<&Span<usize>> {
        self.programs.get(name)
    }

    fn scope(&self, pos: usize) -> Option<&Span<usize>> {
        self.programs.values().find(|s| s.contains(&pos))
    }

    fn commented(&self, offset: usize) -> bool {
        let i = self.comments.partition_point(|range| range.end <= offset);
        self.comments
            .get(i)
            .is_some_and(|range| range.contains(&offset))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Query {
    Include,
    Program,
    Function,
    Symbol,
}

impl Query {
    fn accepts(self, kind: Kind) -> bool {
        match self {
            Self::Include => matches!(kind, Kind::Chunk | Kind::Program),
            Self::Program => kind == Kind::Program,
            Self::Function => kind == Kind::Function,
            Self::Symbol => kind != Kind::Chunk,
        }
    }
}

// Parse the two positions in "vert: program-name:entry" independently.
fn query(source: &str, start: usize, include: bool) -> (Query, Option<&str>) {
    if include {
        return (Query::Include, None);
    }
    let line = source[..start].rsplit('\n').next().unwrap_or_default();
    if let Some((field, value)) = line.split_once(':')
        && CONFIG
            .program_fields
            .iter()
            .any(|key| key == field.trim_start_matches([' ', '\t', '-']).trim_end())
    {
        if value.trim().is_empty() {
            return (Query::Program, None);
        }
        if let Some((program, _)) = value.split_once(':') {
            return (Query::Function, Some(program.trim()));
        }
    }
    (Query::Symbol, None)
}

fn word(source: &str, offset: usize) -> Option<(Span<usize>, Query, Option<&str>)> {
    if !source.is_char_boundary(offset) {
        return None;
    }
    let (left, include) = prefix(source, offset);
    let start = offset - left.len();
    let end = source[offset..]
        .find(|c: char| {
            if include {
                !path_char(c)
            } else {
                !identifier(c) && c != '-' && c != '#'
            }
        })
        .map_or(source.len(), |n| offset + n);
    let (mut kind, program) = query(source, start, include);
    if kind == Query::Symbol && source[end..].trim_start().starts_with('(') {
        kind = Query::Function;
    }
    (start < end).then_some((start..end, kind, program))
}

fn prefix(source: &str, offset: usize) -> (&str, bool) {
    let before = &source[..offset];
    let line = before.rsplit('\n').next().unwrap_or_default().trim_start();
    for key in &CONFIG.include_prefixes {
        if let Some(tail) = line.strip_prefix(key)
            && let Some(start) = tail.trim_start().strip_prefix(['<', '"'])
            && start.chars().all(path_char)
        {
            return (start, true);
        }
    }
    (
        before
            .rsplit(|c: char| !identifier(c) && c != '-' && c != '#')
            .next()
            .unwrap_or_default(),
        false,
    )
}

impl Index {
    // A project can override a built-in chunk using the same include name.
    // Prefer a nearer tree for each include, keeping ties as chooser targets.
    fn chunks_for<'a>(&'a self, from: &str, name: &str) -> Vec<&'a Entry> {
        let stem = name
            .rsplit_once('.')
            .filter(|(_, ext)| CONFIG.chunk_extensions.iter().any(|suffix| suffix == ext))
            .map_or(name, |(stem, _)| stem);
        let mut preferred = Vec::new();
        let mut nearest = 0;
        for entry in self.chunks.get(stem).into_iter().flatten() {
            let Some(target) = &entry.target else {
                continue;
            };
            if target.path == from {
                continue;
            }
            let common = target
                .path
                .split('/')
                .zip(from.split('/'))
                .take_while(|(a, b)| a == b)
                .count();
            if common > nearest {
                preferred.clear();
                nearest = common;
            }
            if common == nearest {
                preferred.push(entry.as_ref());
            }
        }
        preferred
    }

    pub fn remove(&mut self, path: &str) {
        if let Some(file) = self.files.remove(path) {
            for entry in file.entries {
                let table = if entry.kind == Kind::Chunk {
                    &mut self.chunks
                } else {
                    &mut self.symbols
                };
                if let Some(entries) = table.get_mut(&entry.name) {
                    entries.retain(|other| !Arc::ptr_eq(other, &entry));
                    if entries.is_empty() {
                        table.remove(&entry.name);
                    }
                }
            }
        }
    }

    pub fn update(&mut self, path: &str, source: &str) -> Edges {
        self.remove(path);
        let mut edges = Edges::default();
        let file = File::parse(path, source, Some(&mut edges));
        for entry in &file.entries {
            let table = if entry.kind == Kind::Chunk {
                &mut self.chunks
            } else {
                &mut self.symbols
            };
            table
                .entry(entry.name.clone())
                .or_default()
                .push(entry.clone());
        }
        self.files.insert(path.into(), file);
        edges
    }

    // Share one live document between completion, hover, definition and
    // signature help. Never reuse saved entries for the current document.
    fn active(&self, path: &str, source: &str) -> Arc<File> {
        let mut active = self.active.borrow_mut();
        if let Some((cached_path, text, file)) = active.as_ref()
            && cached_path == path
            && text == source
        {
            return file.clone();
        }
        let file = Arc::new(File::parse(path, source, None));
        if source.len() <= 2 * 1024 * 1024 {
            *active = Some((path.into(), source.into(), file.clone()));
        }
        file
    }

    // Exact name queries use one lookup. Prefix queries visit only the
    // matching ordered range and stop as soon as the response is full.
    fn search<'a>(
        &'a self,
        local: &'a File,
        offset: usize,
        name: &str,
        kind: Query,
        program: Option<&str>,
        exact: bool,
    ) -> Vec<&'a Entry> {
        let path = local.path.as_str();
        if local.commented(offset) {
            return vec![];
        }
        let limit = if exact { 256 } else { CONFIG.max_completions };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut add = |e: &'a Entry, out: &mut Vec<&'a Entry>| {
            if kind.accepts(e.kind)
                && (if exact {
                    e.name == name
                } else {
                    e.name.starts_with(name)
                })
                && (exact || seen.insert(e.name.as_str()))
            {
                out.push(e);
            }
            out.len() >= limit
        };

        let primary = match program {
            Some(p) => {
                let Some(scope) = local.program(p) else {
                    return out;
                };
                Some(scope)
            }
            None => local.scope(offset),
        };
        let mut scopes = vec![(local, primary)];
        let mut visited = HashSet::new();
        let mut i = 0;
        while i < scopes.len() {
            let (file, scope) = scopes[i];
            for e in &file.entries {
                if e.kind == Kind::Chunk || (i > 0 && e.kind == Kind::Program) {
                    continue;
                }
                if e.kind != Kind::Program && e.scope.as_ref() != scope {
                    continue;
                }
                if add(e, &mut out) {
                    return out;
                }
            }
            if (exact && !out.is_empty()) || program.is_some() || kind == Query::Program {
                return out;
            }
            if kind == Query::Include {
                if exact {
                    return self
                        .chunks_for(path, name)
                        .into_iter()
                        .take(limit)
                        .collect();
                }
                break;
            }
            for (at, include) in &file.includes {
                if scopes.len() > CONFIG.max_include_files {
                    break;
                }
                if scope.is_some_and(|s| !s.contains(at)) {
                    continue;
                }
                if let Some(nested) = file.program(include) {
                    if !scopes
                        .iter()
                        .any(|(f, s)| std::ptr::eq(*f, file) && *s == Some(nested))
                    {
                        scopes.push((file, Some(nested)));
                    }
                } else {
                    for entry in self.chunks_for(&file.path, include) {
                        let Some(target) = entry.target.as_ref() else {
                            continue;
                        };
                        if target.path != path
                            && visited.insert(target.path.as_str())
                            && let Some(imported) = self.files.get(&target.path)
                        {
                            scopes.push((imported, None));
                        }
                        if scopes.len() > CONFIG.max_include_files {
                            break;
                        }
                    }
                }
            }
            i += 1;
        }

        // The engine library supplements visible declarations. A missing
        // prefix is a single ordered lookup, even for a large engine cache.
        let table = if kind == Query::Include {
            &self.chunks
        } else {
            &self.symbols
        };
        for (candidate, entries) in table.range(name.to_owned()..) {
            if (exact && candidate != name) || !candidate.starts_with(name) {
                break;
            }
            for entry in entries {
                if entry.target.as_ref().is_some_and(|t| t.path == path) {
                    continue;
                }
                if add(entry, &mut out) {
                    return out;
                }
            }
        }
        if kind != Query::Include && (!exact || out.is_empty()) {
            for builtin in BUILTINS.iter() {
                if add(builtin, &mut out) {
                    break;
                }
            }
        }
        out
    }

    pub fn definition(&self, path: &str, source: &str, offset: usize) -> Vec<Location> {
        let Some((span, kind, program)) = word(source, offset) else {
            return vec![];
        };
        let local = self.active(path, source);
        self.search(
            &local,
            span.start,
            &source[span.clone()],
            kind,
            program,
            true,
        )
        .into_iter()
        .filter_map(|e| e.target.clone())
        .collect()
    }

    pub fn complete(&self, path: &str, source: &str, offset: usize) -> Vec<CompletionItem> {
        if !source.is_char_boundary(offset) {
            return vec![];
        }
        let (typed, include) = prefix(source, offset);
        let range = Range::new(
            text::position(source, offset - typed.len()),
            text::position(source, offset),
        );
        let local = self.active(path, source);
        let start = offset - typed.len();
        let (kind, program) = query(source, start, include);
        self.search(&local, start, typed, kind, program, false)
            .into_iter()
            .map(|e| {
                let kind = match e.kind {
                    Kind::Chunk => CompletionKind::File,
                    Kind::Program => CompletionKind::Module,
                    Kind::Function => CompletionKind::Function,
                    Kind::Uniform => CompletionKind::Variable,
                    Kind::Keyword => CompletionKind::Keyword,
                };
                let mut item = CompletionItem::new(&e.name, kind);
                item.replace = Some(range);
                item.detail = Some(e.label.clone());
                item
            })
            .collect()
    }

    pub fn hover(&self, path: &str, source: &str, offset: usize) -> Option<Hover> {
        let (span, kind, program) = word(source, offset)?;
        let local = self.active(path, source);
        let entry = self
            .search(
                &local,
                span.start,
                &source[span.clone()],
                kind,
                program,
                true,
            )
            .into_iter()
            .next()?;
        Some(
            Hover::new(format!("~~~glsl\n{}\n~~~", entry.label)).range(Range::new(
                text::position(source, span.start),
                text::position(source, span.end),
            )),
        )
    }

    pub fn signature_help(&self, path: &str, source: &str, offset: usize) -> Option<SignatureHelp> {
        let before = source.get(..offset)?;
        let mut calls = vec![];
        for token in lex(before) {
            match &before[token.range.clone()] {
                "(" => calls.push((token.range.start, 0u32)),
                ")" => {
                    calls.pop();
                }
                "," => {
                    if let Some((_, count)) = calls.last_mut() {
                        *count += 1
                    }
                }
                _ => {}
            }
        }
        let (open, active_parameter) = calls.pop()?;
        let name = before[..open]
            .trim_end()
            .rsplit(|c: char| !identifier(c))
            .next()?;
        let mut seen = HashSet::new();
        let local = self.active(path, source);
        let signatures: Vec<_> = self
            .search(&local, open, name, Query::Function, None, true)
            .into_iter()
            .filter(|e| seen.insert(e.label.as_str()))
            .take(CONFIG.max_signatures)
            .map(|e| {
                let params = e
                    .label
                    .split_once('(')
                    .and_then(|(_, args)| args.strip_suffix(')'))
                    .unwrap_or_default();
                let parameters = params
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty() && *p != "void")
                    .map(|p| Parameter {
                        label: ParameterLabel::Text(p.into()),
                        documentation: None,
                    })
                    .collect();
                Signature {
                    label: e.label.clone(),
                    parameters,
                    documentation: None,
                }
            })
            .collect();
        let active_signature = signatures
            .iter()
            .position(|s| s.parameters.len() > active_parameter as usize)
            .unwrap_or_default() as u32;
        (!signatures.is_empty()).then_some(SignatureHelp {
            signatures,
            active_signature,
            active_parameter,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    const EFFECT: &str = r#"CCEffect %{
  techniques:
  - passes:
    - vert: shade-vs:main
      frag: shade-fs:main # }%
}%
CCProgram shade-vs %{
  #include <common/math>
  uniform Params { vec4 tint; float exposure; };
  // uniform float hidden;
  vec4 main () { return tint; }
}%"#;

    #[test]
    fn syntax_is_project_gated_and_ignores_commented_braces() {
        let mock = MockHost::install();
        mock.set_project_root(Some("/project"));
        let mut plugin = crate::Cocos::default();
        let language = "cocos-effect";
        assert!(plugin.highlights(language, EFFECT).is_empty());
        plugin
            .projects
            .insert("/project".into(), Default::default());
        assert!(!plugin.highlights(language, EFFECT).is_empty());
        assert_eq!(plugin.outline(language, EFFECT).len(), 5);
        let folds = plugin.folding(language, EFFECT);
        assert_eq!(folds.len(), 2);
        assert_eq!((folds[0].start_line, folds[0].end_line), (0, 5));
        mock.set_project_root(Some("/unity"));
        assert!(plugin.highlights(language, EFFECT).is_empty());
        assert!(plugin.outline(language, EFFECT).is_empty());
        assert!(plugin.folding(language, EFFECT).is_empty());
    }

    #[test]
    fn blocks_symbols_and_links() {
        let _mock = MockHost::install();
        let doc = Document {
            text: EFFECT.into(),
            ..Document::default()
        };
        assert!(diagnostics(&doc).is_empty());
        let embedded = injections(&doc);
        assert_eq!(embedded[0].language, "yaml");
        assert_eq!(embedded[1].language, "glsl");
        let symbols = document_symbols(&doc);
        assert_eq!(
            symbols.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["CCEffect", "shade-vs", "tint", "exposure", "main"]
        );
        assert_eq!(symbols[4].parent, Some(1));
        let edges = Index::default().update("assets/test.effect", EFFECT);
        assert!(
            edges
                .references
                .iter()
                .any(|r| r.key == "shader:chunk:common/math")
        );
        assert!(
            edges
                .references
                .iter()
                .any(|r| r.key == "shader:program:assets/test.effect#shade-vs")
        );
        let tokens = lex(EFFECT);
        assert!(
            tokens
                .windows(2)
                .all(|p| p[0].range.end <= p[1].range.start)
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == H::Property && &EFFECT[t.range.clone()] == "techniques")
        );
    }

    #[test]
    fn indexed_chunks_and_nested_calls() {
        let mut index = Index::default();
        let path = "chunks/common/math.chunk";
        index.update(path,"uniform sampler2D image;\nfloat scale(vec2 v, float factor) { return length(v) * factor; }");
        let prefix = "#include <common/m";
        let items = index.complete("file.effect", prefix, prefix.len());
        assert_eq!(items[0].insert_text, "common/math");
        assert_eq!(items[0].replace.unwrap().start.character, 10);
        assert!(
            index
                .hover("file.effect", "#include <common/math>", 13)
                .is_some()
        );
        assert!(
            index
                .hover("file.effect", "image", 1)
                .unwrap()
                .markdown
                .contains("sampler2D")
        );
        let call = "scale(vec2(1,2), /* , */ ";
        let help = index
            .signature_help("file.effect", call, call.len())
            .unwrap();
        assert_eq!(help.active_parameter, 1);
        assert_eq!(help.signatures[0].parameters.len(), 2);
        index.remove(path);
        assert!(
            index
                .complete("file.effect", prefix, prefix.len())
                .is_empty()
        );
        assert!(index.signature_help("file.effect", "mix(", 4).is_some());
    }

    #[test]
    fn yaml_links_and_live_scopes_select_the_right_program() {
        let mut index = Index::default();
        let path = "/project/assets/Main.effect";
        let saved = "CCProgram old %{\nfloat stale(float a) { return a; }\n}%";
        index.update(path, saved);
        let text = r#"CCEffect %{
  - vert: first-vs:main
    frag: second-fs:main
}%
CCProgram first-vs %{
  uniform float tint;
  vec4 main () { return vec4(tint); }
}%
CCProgram second-fs %{
  /*😀*/ uniform vec4 tint;
  vec4 main () { return tint; }
}%"#;
        let first = text.find("first-vs").unwrap();
        let def = index.definition(path, text, first + 3);
        assert_eq!(def.len(), 1);
        assert_eq!(
            def[0].range.start,
            text::position(text, text.rfind("first-vs").unwrap())
        );
        let entry = text.find("second-fs:main").unwrap() + "second-fs:".len();
        let def = index.definition(path, text, entry + 2);
        assert_eq!(def.len(), 1);
        assert_eq!(
            def[0].range.start,
            text::position(text, text.rfind("main").unwrap())
        );
        let tint = text.rfind("tint").unwrap();
        let def = index.definition(path, text, tint + 2);
        assert_eq!(def.len(), 1);
        assert_eq!(
            def[0].range.start,
            text::position(
                text,
                text.find("tint;\n  vec4 main () { return tint").unwrap()
            )
        );
        assert!(
            index
                .hover(path, text, tint + 2)
                .unwrap()
                .markdown
                .contains("vec4")
        );
        assert!(index.definition(path, "stale()", 1).is_empty());
        assert!(index.definition(path, "// tint", 5).is_empty());
    }

    #[test]
    fn include_chains_outrank_unrelated_functions_and_handle_cycles() {
        let mut index = Index::default();
        let entry = "/project/assets/entry.chunk";
        let engine = "/project/engine/editor/assets/chunks/math/light.chunk";
        let inner = "/project/engine/editor/assets/chunks/common/noise.chunk";
        let other = "/project/assets/chunks/misc/unused.chunk";
        index.update(other, "void illuminate() {}");
        index.update(engine, "#include <common/noise>");
        index.update(
            inner,
            "#include <math/light>\nfloat illuminate(float x) { return x; }",
        );
        let text = "#include <math/light>\nilluminate(";
        let targets = index.definition(entry, text, text.find("light").unwrap());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].path, engine);
        let pos = text.find("illuminate").unwrap();
        let targets = index.definition(entry, text, pos + 3);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].path, inner);
        let signatures = index
            .signature_help(entry, text, text.len())
            .unwrap()
            .signatures;
        assert_eq!(signatures.len(), 1);
        assert!(signatures[0].label.contains("float x"));
        assert!(
            index.complete(entry, text, pos + 3)[0]
                .detail
                .as_ref()
                .unwrap()
                .contains("float x")
        );
        index.update(inner, "float changed() { return 1.0; }");
        let targets = index.definition(entry, text, pos + 3);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].path, other);
        index.remove(engine);
        assert!(
            index
                .definition(entry, text, text.find("light").unwrap())
                .is_empty()
        );
        assert!(index.complete(entry, "never_exists", 12).is_empty());
    }

    #[test]
    fn project_overrides_win_independently_of_index_order() {
        let mut index = Index::default();
        let engine = "/project/engine/editor/assets/chunks/common/base.chunk";
        let game = "/project/assets/chunks/common/base.chunk";
        let path = "/project/assets/main.chunk";
        let text = "#include \"common/base.chunk\"\nlight(";
        let pos = text.find("base").unwrap();
        index.update(engine, "int light(int a) { return a; }");
        index.update(game, "float light(float a) { return a; }");
        for cursor in [pos, text.find("light").unwrap()] {
            let def = index.definition(path, text, cursor);
            assert_eq!(def.len(), 1);
            assert_eq!(def[0].path, game);
        }
        let engine_file = "/project/engine/editor/assets/chunks/post/ambient.chunk";
        assert_eq!(index.definition(engine_file, text, pos)[0].path, engine);
        index.remove(game);
        assert_eq!(index.definition(path, text, pos)[0].path, engine);
    }

    #[test]
    fn local_program_includes_resolve_without_a_saved_index() {
        let index = Index::default();
        let path = "/project/assets/demo.effect";
        let text = "CCProgram helpers %{\nfloat brighten(float v) { return v; }\n}%\nCCProgram shade-fs %{\n#include <helpers>\nvec4 main () { return vec4(brighten(1.)); }\n}%";
        for name in ["helpers", "brighten"] {
            let def = index.definition(path, text, text.rfind(name).unwrap());
            assert_eq!(def.len(), 1);
            assert_eq!(def[0].path, path);
            assert_eq!(
                def[0].range.start,
                text::position(text, text.find(name).unwrap())
            );
        }
    }

    #[test]
    fn incomplete_block_and_utf16() {
        let doc = Document {
            text: "/*😀*/ CCProgram lit %{\nuniform float light;".into(),
            ..Document::default()
        };
        let problems = diagnostics(&doc);
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].range.start.character, 17);
        assert_eq!(semantic_tokens(&doc).len(), 2);
        let source = "uniform float light;\nli";
        assert!(
            Index::default()
                .complete("a.chunk", source, source.len())
                .iter()
                .any(|item| item.label == "light")
        );
    }
}
