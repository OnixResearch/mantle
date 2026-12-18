//! Pillar #7: build-graph query DSL (`mantle query`), zero-contention IDE project generation
//! (`mantle ide`), and Perfetto/Chrome critical-path flamegraph traces ([`BuildTraceRecorder`]).
//!
//! - [`BuildTargetGraph`] + [`eval_graph_query`]: a Buck2/Bazel-flavoured query language over the
//!   workspace target graph. Supported syntax:
//!   - literals/wildcards: `//...`, `//crates/...`, `//crates/foo:bar`, `//crates/foo`
//!   - set operators (all left-associative, equal precedence; use parentheses to group):
//!     `+`/`union`, `-`/`except`, `^`/`intersect`
//!   - functions: `deps(e[, depth])`, `rdeps(universe, e[, depth])`, `somepath(a, b)`,
//!     `allpaths(a, b)`, `kind(pattern, e)`, `attrfilter(attr, pattern, e)`
//!
//!   Patterns without `*`/`?` match as substrings; patterns with them are anchored globs.
//! - [`BuildTargetGraph::from_cargo_workspace`] and [`generate_rust_project_json`] read
//!   `Cargo.toml` files directly, so they never touch Cargo's package-cache or build locks.
//! - [`generate_compile_commands_json`]: Clang JSON compilation database.
//! - [`BuildTraceRecorder`]: records build spans, computes the exact longest weighted path of the
//!   span DAG, and emits Chrome Trace Event Format JSON that Perfetto loads directly.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::RunError;

const MANIFEST_NAME: &str = "Cargo.toml";
const DEFAULT_EDITION: &str = "2015";
const ROOT_LABEL_PREFIX: &str = "//";
const WILDCARD_ALL: &str = "...";
const TRACE_PID: u32 = 1;
/// Chrome trace reserved colour name used to highlight critical-path spans.
const CRITICAL_COLOR: &str = "terrible";

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

// ---------------------------------------------------------------------------------------------
// Target graph
// ---------------------------------------------------------------------------------------------

/// One node of the build target graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetNode {
    /// Buck-style label, e.g. `//crates/crunch-store:crunch-store`.
    pub label: String,
    /// Rule kind, e.g. `rust_library`, `rust_binary`, `nickel_drv`.
    pub kind: String,
    /// Labels of direct dependencies.
    #[serde(default)]
    pub deps: Vec<String>,
    /// Free-form string attributes (queried by `attrfilter`).
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
}

/// The whole target graph keyed by label.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildTargetGraph {
    pub targets: BTreeMap<String, TargetNode>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GraphFile {
    Graph(BuildTargetGraph),
    List(Vec<TargetNode>),
}

impl BuildTargetGraph {
    /// Build a graph from nodes, keyed by their labels.
    pub fn from_nodes(nodes: impl IntoIterator<Item = TargetNode>) -> Self {
        let targets = nodes.into_iter().map(|n| (n.label.clone(), n)).collect();
        Self { targets }
    }

    /// Load a graph from a JSON file holding either `{"targets": {...}}` or `[TargetNode, ...]`.
    pub fn from_json_file(path: &Path) -> Result<Self, RunError> {
        let text = fs::read_to_string(path).map_err(|e| internal(format!("read graph {}: {e}", path.display())))?;
        let parsed: GraphFile =
            serde_json::from_str(&text).map_err(|e| internal(format!("parse graph {}: {e}", path.display())))?;
        Ok(match parsed {
            GraphFile::Graph(g) => Self::from_nodes(g.targets.into_values()),
            GraphFile::List(nodes) => Self::from_nodes(nodes),
        })
    }

    /// Scan a Cargo workspace's manifests (no `cargo metadata`, no lock contention) into a graph.
    ///
    /// `deps` holds normal and build path-dependencies between workspace members; dev-dependencies
    /// are recorded in the `dev_deps` attribute so they cannot introduce cycles.
    pub fn from_cargo_workspace(workspace_root: &Path) -> Result<Self, RunError> {
        let members = scan_workspace(workspace_root)?;
        let by_dir: BTreeMap<&str, usize> = members.iter().enumerate().map(|(i, m)| (m.dir.as_str(), i)).collect();
        let label_of_dir = |dir: &str| by_dir.get(dir).map(|&i| members[i].label());
        let mut nodes = Vec::with_capacity(members.len());
        for m in &members {
            let resolve = |refs: &[DepRef]| -> Vec<String> {
                let mut out: Vec<String> =
                    refs.iter().filter(|d| d.dir != m.dir).filter_map(|d| label_of_dir(&d.dir)).collect();
                out.sort();
                out.dedup();
                out
            };
            let mut attrs = BTreeMap::new();
            attrs.insert("package".to_string(), m.package_name.clone());
            attrs.insert("crate_name".to_string(), m.crate_name.clone());
            attrs.insert("edition".to_string(), m.edition.clone());
            attrs.insert("manifest".to_string(), manifest_rel(&m.dir));
            if let Some(v) = &m.version {
                attrs.insert("version".to_string(), v.clone());
            }
            if let Some(lib) = &m.lib_root {
                attrs.insert("root_module".to_string(), lib.clone());
            }
            if let Some(bin) = &m.bin_root {
                attrs.insert("bin_root".to_string(), bin.clone());
            }
            let dev = resolve(&m.dev_deps);
            if !dev.is_empty() {
                attrs.insert("dev_deps".to_string(), dev.join(","));
            }
            nodes.push(TargetNode {
                label: m.label(),
                kind: m.kind().to_string(),
                deps: resolve(&m.deps),
                attrs,
            });
        }
        Ok(Self::from_nodes(nodes))
    }
}

fn manifest_rel(dir: &str) -> String {
    if dir.is_empty() {
        MANIFEST_NAME.to_string()
    } else {
        format!("{dir}/{MANIFEST_NAME}")
    }
}

fn package_of(label: &str) -> &str {
    let rest = label.strip_prefix(ROOT_LABEL_PREFIX).unwrap_or(label);
    rest.split(':').next().unwrap_or(rest)
}

// ---------------------------------------------------------------------------------------------
// Cargo workspace scanner (shared by graph + IDE generator)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DepRef {
    /// Dependency key as written in the manifest (crate name with `-`).
    key: String,
    /// Workspace-relative directory of the dependency.
    dir: String,
}

#[derive(Debug, Clone)]
struct MemberInfo {
    /// Workspace-relative directory, `/` separated; empty for the root package.
    dir: String,
    package_name: String,
    crate_name: String,
    edition: String,
    version: Option<String>,
    lib_root: Option<String>,
    bin_root: Option<String>,
    proc_macro: bool,
    deps: Vec<DepRef>,
    dev_deps: Vec<DepRef>,
}

impl MemberInfo {
    fn label(&self) -> String {
        format!("{ROOT_LABEL_PREFIX}{}:{}", self.dir, self.package_name)
    }

    fn kind(&self) -> &'static str {
        match (self.lib_root.is_some(), self.bin_root.is_some()) {
            (true, _) if self.proc_macro => "rust_proc_macro",
            (true, _) => "rust_library",
            (false, true) => "rust_binary",
            (false, false) => "cargo_package",
        }
    }
}

/// Lexically normalise a relative path into a `/`-separated string (`""` for the root).
fn normalize_rel(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(c) => parts.push(c.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts.join("/")
}

fn read_toml(path: &Path) -> Result<toml::Table, RunError> {
    let text = fs::read_to_string(path).map_err(|e| internal(format!("read {}: {e}", path.display())))?;
    text.parse::<toml::Table>().map_err(|e| internal(format!("parse {}: {e}", path.display())))
}

fn str_of<'a>(table: &'a toml::Table, key: &str) -> Option<&'a str> {
    table.get(key).and_then(toml::Value::as_str)
}

fn table_of<'a>(table: &'a toml::Table, key: &str) -> Option<&'a toml::Table> {
    table.get(key).and_then(toml::Value::as_table)
}

fn expand_members(root: &Path, ws: &toml::Table) -> Result<Vec<String>, RunError> {
    let list = |key: &str| -> Vec<String> {
        ws.get(key)
            .and_then(toml::Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| normalize_rel(Path::new(s)))).collect())
            .unwrap_or_default()
    };
    let excluded: BTreeSet<String> = list("exclude").into_iter().collect();
    let mut dirs = BTreeSet::new();
    for raw in ws
        .get("members")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
    {
        if let Some(parent) = raw.strip_suffix("/*") {
            let base = root.join(parent);
            let entries = fs::read_dir(&base).map_err(|e| internal(format!("read_dir {}: {e}", base.display())))?;
            for entry in entries.flatten() {
                let rel = normalize_rel(&Path::new(parent).join(entry.file_name()));
                if entry.path().join(MANIFEST_NAME).is_file() {
                    dirs.insert(rel);
                }
            }
        } else {
            dirs.insert(normalize_rel(Path::new(raw)));
        }
    }
    Ok(dirs.into_iter().filter(|d| !excluded.contains(d)).collect())
}

fn collect_deps(tables: &[&toml::Table], ws_deps: Option<&toml::Table>, member_dir: &str) -> Vec<DepRef> {
    let mut out = Vec::new();
    for table in tables {
        for (key, spec) in *table {
            let Some(spec) = spec.as_table() else { continue };
            let dir = if let Some(p) = str_of(spec, "path") {
                Some(normalize_rel(&Path::new(member_dir).join(p)))
            } else if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                ws_deps
                    .and_then(|w| table_of(w, key))
                    .and_then(|w| str_of(w, "path"))
                    .map(|p| normalize_rel(Path::new(p)))
            } else {
                None
            };
            if let Some(dir) = dir {
                out.push(DepRef { key: key.clone(), dir });
            }
        }
    }
    out
}

/// Gather a dependency table of the given kind from the top level and every `[target.*]` table.
fn dep_tables<'a>(manifest: &'a toml::Table, section: &str) -> Vec<&'a toml::Table> {
    let mut tables: Vec<&toml::Table> = table_of(manifest, section).into_iter().collect();
    if let Some(targets) = table_of(manifest, "target") {
        for cfg in targets.values().filter_map(toml::Value::as_table) {
            tables.extend(table_of(cfg, section));
        }
    }
    tables
}

fn scan_workspace(workspace_root: &Path) -> Result<Vec<MemberInfo>, RunError> {
    let root = fs::canonicalize(workspace_root)
        .map_err(|e| internal(format!("canonicalize {}: {e}", workspace_root.display())))?;
    let root_manifest = read_toml(&root.join(MANIFEST_NAME))?;
    let ws = table_of(&root_manifest, "workspace");
    let ws_deps = ws.and_then(|w| table_of(w, "dependencies"));
    let ws_pkg = ws.and_then(|w| table_of(w, "package"));

    let mut dirs: Vec<String> = Vec::new();
    if root_manifest.contains_key("package") {
        dirs.push(String::new());
    }
    if let Some(ws) = ws {
        dirs.extend(expand_members(&root, ws)?);
    }

    let mut members = Vec::new();
    for dir in dirs {
        let manifest_path = root.join(&dir).join(MANIFEST_NAME);
        let manifest = if dir.is_empty() {
            root_manifest.clone()
        } else {
            read_toml(&manifest_path)?
        };
        let Some(pkg) = table_of(&manifest, "package") else {
            continue;
        };
        let package_name = str_of(pkg, "name")
            .ok_or_else(|| internal(format!("{}: missing package.name", manifest_path.display())))?
            .to_string();
        let inherited = |key: &str| -> Option<String> {
            match pkg.get(key) {
                Some(toml::Value::String(s)) => Some(s.clone()),
                Some(toml::Value::Table(t)) if t.get("workspace").and_then(toml::Value::as_bool) == Some(true) => {
                    ws_pkg.and_then(|w| str_of(w, key)).map(str::to_string)
                }
                _ => None,
            }
        };
        let edition = inherited("edition").unwrap_or_else(|| DEFAULT_EDITION.to_string());
        let version = inherited("version");

        let lib = table_of(&manifest, "lib");
        let lib_rel = lib
            .and_then(|l| str_of(l, "path"))
            .map_or_else(|| "src/lib.rs".to_string(), |p| normalize_rel(Path::new(p)));
        let lib_root = root.join(&dir).join(&lib_rel).is_file().then(|| join_rel(&dir, &lib_rel));
        let proc_macro =
            lib.and_then(|l| l.get("proc-macro").or_else(|| l.get("proc_macro"))).and_then(toml::Value::as_bool)
                == Some(true);
        let crate_name = lib.and_then(|l| str_of(l, "name")).unwrap_or(&package_name).replace('-', "_");

        let explicit_bins = manifest
            .get("bin")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table)
            .filter_map(|b| str_of(b, "path"))
            .map(|p| normalize_rel(Path::new(p)));
        let bin_root = explicit_bins
            .chain(std::iter::once("src/main.rs".to_string()))
            .find(|rel| root.join(&dir).join(rel).is_file())
            .map(|rel| join_rel(&dir, &rel));

        let mut normal = dep_tables(&manifest, "dependencies");
        normal.extend(dep_tables(&manifest, "build-dependencies"));
        members.push(MemberInfo {
            deps: collect_deps(&normal, ws_deps, &dir),
            dev_deps: collect_deps(&dep_tables(&manifest, "dev-dependencies"), ws_deps, &dir),
            dir,
            package_name,
            crate_name,
            edition,
            version,
            lib_root,
            bin_root,
            proc_macro,
        });
    }
    Ok(members)
}

fn join_rel(dir: &str, rel: &str) -> String {
    if dir.is_empty() {
        rel.to_string()
    } else {
        format!("{dir}/{rel}")
    }
}

// ---------------------------------------------------------------------------------------------
// Query language: AST + parser
// ---------------------------------------------------------------------------------------------

/// Parsed query expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryExpr {
    /// Target literal or wildcard pattern (`//...`, `//a/...`, `//a:b`, `//a`).
    Target(String),
    Union(Box<QueryExpr>, Box<QueryExpr>),
    Except(Box<QueryExpr>, Box<QueryExpr>),
    Intersect(Box<QueryExpr>, Box<QueryExpr>),
    Deps(Box<QueryExpr>, Option<usize>),
    Rdeps(Box<QueryExpr>, Box<QueryExpr>, Option<usize>),
    SomePath(Box<QueryExpr>, Box<QueryExpr>),
    AllPaths(Box<QueryExpr>, Box<QueryExpr>),
    Kind(String, Box<QueryExpr>),
    AttrFilter(String, String, Box<QueryExpr>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    LParen,
    RParen,
    Comma,
    Plus,
    Minus,
    Caret,
    Word(String),
    Quoted(String),
    Eof,
}

impl Tok {
    fn describe(&self) -> String {
        match self {
            Tok::LParen => "`(`".into(),
            Tok::RParen => "`)`".into(),
            Tok::Comma => "`,`".into(),
            Tok::Plus => "`+`".into(),
            Tok::Minus => "`-`".into(),
            Tok::Caret => "`^`".into(),
            Tok::Word(w) => format!("`{w}`"),
            Tok::Quoted(q) => format!("\"{q}\""),
            Tok::Eof => "end of query".into(),
        }
    }
}

fn is_word_break(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | ',' | '+' | '^' | '"' | '\'')
}

fn parse_error(src: &str, pos: usize, msg: &str) -> RunError {
    let col = src[..pos.min(src.len())].chars().count();
    RunError::Eval(format!("query parse error at column {}: {msg}\n  {src}\n  {}^", col + 1, " ".repeat(col)))
}

fn lex(src: &str) -> Result<Vec<(Tok, usize)>, RunError> {
    let mut toks = Vec::new();
    let mut chars = src.char_indices().peekable();
    while let Some(&(pos, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let simple = match c {
            '(' => Some(Tok::LParen),
            ')' => Some(Tok::RParen),
            ',' => Some(Tok::Comma),
            '+' => Some(Tok::Plus),
            '-' => Some(Tok::Minus),
            '^' => Some(Tok::Caret),
            _ => None,
        };
        if let Some(tok) = simple {
            chars.next();
            toks.push((tok, pos));
        } else if c == '"' || c == '\'' {
            chars.next();
            let mut text = String::new();
            let mut closed = false;
            for (_, ch) in chars.by_ref() {
                if ch == c {
                    closed = true;
                    break;
                }
                text.push(ch);
            }
            if !closed {
                return Err(parse_error(src, pos, "unterminated string literal"));
            }
            toks.push((Tok::Quoted(text), pos));
        } else {
            // `-` is a word character mid-word so labels like `crunch-store` stay intact.
            let mut word = String::new();
            while let Some(&(_, ch)) = chars.peek() {
                if is_word_break(ch) {
                    break;
                }
                word.push(ch);
                chars.next();
            }
            toks.push((Tok::Word(word), pos));
        }
    }
    toks.push((Tok::Eof, src.len()));
    Ok(toks)
}

struct Parser<'a> {
    src: &'a str,
    toks: Vec<(Tok, usize)>,
    idx: usize,
}

impl Parser<'_> {
    fn peek(&self) -> &Tok {
        &self.toks[self.idx].0
    }

    fn pos(&self) -> usize {
        self.toks[self.idx].1
    }

    fn bump(&mut self) -> (Tok, usize) {
        let item = self.toks[self.idx].clone();
        if self.idx + 1 < self.toks.len() {
            self.idx += 1;
        }
        item
    }

    fn fail<T>(&self, msg: &str) -> Result<T, RunError> {
        Err(parse_error(self.src, self.pos(), msg))
    }

    fn expect(&mut self, want: &Tok, what: &str) -> Result<(), RunError> {
        if self.peek() == want {
            self.bump();
            Ok(())
        } else {
            let found = self.peek().describe();
            self.fail(&format!("expected {what}, found {found}"))
        }
    }

    fn parse_expr(&mut self) -> Result<QueryExpr, RunError> {
        let mut left = self.parse_term()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => 0,
                Tok::Minus => 1,
                Tok::Caret => 2,
                Tok::Word(w) if w == "union" => 0,
                Tok::Word(w) if w == "except" => 1,
                Tok::Word(w) if w == "intersect" => 2,
                _ => return Ok(left),
            };
            self.bump();
            let right = Box::new(self.parse_term()?);
            let l = Box::new(left);
            left = match op {
                0 => QueryExpr::Union(l, right),
                1 => QueryExpr::Except(l, right),
                _ => QueryExpr::Intersect(l, right),
            };
        }
    }

    fn parse_term(&mut self) -> Result<QueryExpr, RunError> {
        let pos = self.pos();
        match self.bump().0 {
            Tok::LParen => {
                let inner = self.parse_expr()?;
                self.expect(&Tok::RParen, "`)`")?;
                Ok(inner)
            }
            Tok::Word(w) if *self.peek() == Tok::LParen => {
                self.bump();
                self.parse_call(&w, pos)
            }
            Tok::Word(w) | Tok::Quoted(w) if w.starts_with(ROOT_LABEL_PREFIX) => Ok(QueryExpr::Target(w)),
            Tok::Word(w) => Err(parse_error(
                self.src,
                pos,
                &format!("expected a target pattern starting with `//` or a function call, found `{w}`"),
            )),
            other => Err(parse_error(
                self.src,
                pos,
                &format!("expected a target pattern or expression, found {}", other.describe()),
            )),
        }
    }

    fn comma(&mut self) -> Result<(), RunError> {
        self.expect(&Tok::Comma, "`,`")
    }

    fn string_arg(&mut self, what: &str) -> Result<String, RunError> {
        match self.peek().clone() {
            Tok::Word(w) | Tok::Quoted(w) => {
                self.bump();
                Ok(w)
            }
            other => self.fail(&format!("expected {what}, found {}", other.describe())),
        }
    }

    fn optional_depth(&mut self) -> Result<Option<usize>, RunError> {
        if *self.peek() != Tok::Comma {
            return Ok(None);
        }
        self.bump();
        let pos = self.pos();
        let text = self.string_arg("a depth")?;
        text.parse::<usize>()
            .map(Some)
            .map_err(|_| parse_error(self.src, pos, &format!("depth must be a non-negative integer, found `{text}`")))
    }

    fn parse_call(&mut self, name: &str, name_pos: usize) -> Result<QueryExpr, RunError> {
        let expr = match name {
            "deps" => {
                let e = self.parse_expr()?;
                QueryExpr::Deps(Box::new(e), self.optional_depth()?)
            }
            "rdeps" => {
                let universe = self.parse_expr()?;
                self.comma()?;
                let e = self.parse_expr()?;
                QueryExpr::Rdeps(Box::new(universe), Box::new(e), self.optional_depth()?)
            }
            "somepath" | "allpaths" => {
                let from = Box::new(self.parse_expr()?);
                self.comma()?;
                let to = Box::new(self.parse_expr()?);
                if name == "somepath" {
                    QueryExpr::SomePath(from, to)
                } else {
                    QueryExpr::AllPaths(from, to)
                }
            }
            "kind" => {
                let pattern = self.string_arg("a kind pattern")?;
                self.comma()?;
                QueryExpr::Kind(pattern, Box::new(self.parse_expr()?))
            }
            "attrfilter" => {
                let attr = self.string_arg("an attribute name")?;
                self.comma()?;
                let pattern = self.string_arg("a value pattern")?;
                self.comma()?;
                QueryExpr::AttrFilter(attr, pattern, Box::new(self.parse_expr()?))
            }
            _ => {
                return Err(parse_error(
                    self.src,
                    name_pos,
                    &format!("unknown function `{name}` (expected deps, rdeps, somepath, allpaths, kind, attrfilter)"),
                ));
            }
        };
        self.expect(&Tok::RParen, "`)` to close function call")?;
        Ok(expr)
    }
}

/// Parse a query expression string.
pub fn parse_query_expr(src: &str) -> Result<QueryExpr, RunError> {
    let mut parser = Parser {
        src,
        toks: lex(src)?,
        idx: 0,
    };
    if *parser.peek() == Tok::Eof {
        return parser.fail("empty query");
    }
    let expr = parser.parse_expr()?;
    if *parser.peek() != Tok::Eof {
        let found = parser.peek().describe();
        return parser.fail(&format!("unexpected {found} after expression"));
    }
    Ok(expr)
}

// ---------------------------------------------------------------------------------------------
// Query evaluation
// ---------------------------------------------------------------------------------------------

/// Result of evaluating a query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct QueryResult {
    /// Matching target labels.
    pub targets: BTreeSet<String>,
    /// Ordered path when the top-level expression is `somepath(...)`.
    pub path_order: Option<Vec<String>>,
}

fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

fn pattern_matches(pattern: &str, text: &str) -> bool {
    if pattern.contains(['*', '?']) {
        glob_match(pattern.as_bytes(), text.as_bytes())
    } else {
        text.contains(pattern)
    }
}

impl BuildTargetGraph {
    fn deps_of<'a>(&'a self, label: &str) -> impl Iterator<Item = &'a str> + 'a {
        self.targets
            .get(label)
            .into_iter()
            .flat_map(|n| n.deps.iter())
            .filter(|d| self.targets.contains_key(d.as_str()))
            .map(String::as_str)
    }

    fn reverse_edges(&self, universe: &BTreeSet<String>) -> BTreeMap<String, Vec<String>> {
        let mut rev: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for node in universe {
            for dep in self.deps_of(node) {
                if universe.contains(dep) {
                    rev.entry(dep.to_string()).or_default().push(node.clone());
                }
            }
        }
        rev
    }

    fn forward_closure(&self, roots: &BTreeSet<String>, depth: Option<usize>) -> BTreeSet<String> {
        bfs(roots, depth, |n| self.deps_of(n).map(str::to_string).collect())
    }

    fn resolve_pattern(&self, pattern: &str) -> Result<BTreeSet<String>, RunError> {
        let rest = pattern.strip_prefix(ROOT_LABEL_PREFIX).unwrap_or(pattern);
        let all = |keep: &dyn Fn(&str) -> bool| -> BTreeSet<String> {
            self.targets.keys().filter(|l| keep(l)).cloned().collect()
        };
        if rest == WILDCARD_ALL {
            return Ok(all(&|_| true));
        }
        if let Some(prefix) = rest.strip_suffix("/...") {
            return Ok(all(&|l| {
                let pkg = package_of(l);
                pkg == prefix || pkg.strip_prefix(prefix).is_some_and(|r| r.starts_with('/'))
            }));
        }
        if let Some((pkg, name)) = rest.split_once(':') {
            if name == "all" {
                let found = all(&|l| package_of(l) == pkg);
                return non_empty(found, pattern);
            }
            return non_empty(all(&|l| l == pattern), pattern);
        }
        non_empty(all(&|l| package_of(l) == rest), pattern)
    }

    fn some_path(&self, from: &BTreeSet<String>, to: &BTreeSet<String>) -> Vec<String> {
        let mut parent: HashMap<String, Option<String>> = HashMap::new();
        let mut queue = VecDeque::new();
        for src in from {
            parent.insert(src.clone(), None);
            queue.push_back(src.clone());
        }
        while let Some(node) = queue.pop_front() {
            if to.contains(&node) {
                let mut path = vec![node.clone()];
                let mut cur = node;
                while let Some(Some(p)) = parent.get(&cur) {
                    path.push(p.clone());
                    cur = p.clone();
                }
                path.reverse();
                return path;
            }
            for dep in self.deps_of(&node) {
                if !parent.contains_key(dep) {
                    parent.insert(dep.to_string(), Some(node.clone()));
                    queue.push_back(dep.to_string());
                }
            }
        }
        Vec::new()
    }
}

fn non_empty(found: BTreeSet<String>, pattern: &str) -> Result<BTreeSet<String>, RunError> {
    if found.is_empty() {
        Err(RunError::Eval(format!("query: no targets match `{pattern}`")))
    } else {
        Ok(found)
    }
}

fn bfs(roots: &BTreeSet<String>, depth: Option<usize>, neighbors: impl Fn(&str) -> Vec<String>) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = roots.clone();
    let mut frontier: Vec<String> = roots.iter().cloned().collect();
    let mut level = 0usize;
    while !frontier.is_empty() && depth.is_none_or(|d| level < d) {
        let mut next = Vec::new();
        for node in &frontier {
            for n in neighbors(node) {
                if seen.insert(n.clone()) {
                    next.push(n);
                }
            }
        }
        frontier = next;
        level += 1;
    }
    seen
}

/// Evaluate a parsed expression to a set of labels.
pub fn eval_query_expr(graph: &BuildTargetGraph, expr: &QueryExpr) -> Result<BTreeSet<String>, RunError> {
    Ok(match expr {
        QueryExpr::Target(p) => graph.resolve_pattern(p)?,
        QueryExpr::Union(a, b) => {
            let mut s = eval_query_expr(graph, a)?;
            s.extend(eval_query_expr(graph, b)?);
            s
        }
        QueryExpr::Except(a, b) => {
            let rhs = eval_query_expr(graph, b)?;
            eval_query_expr(graph, a)?.difference(&rhs).cloned().collect()
        }
        QueryExpr::Intersect(a, b) => {
            let rhs = eval_query_expr(graph, b)?;
            eval_query_expr(graph, a)?.intersection(&rhs).cloned().collect()
        }
        QueryExpr::Deps(e, depth) => graph.forward_closure(&eval_query_expr(graph, e)?, *depth),
        QueryExpr::Rdeps(universe, e, depth) => {
            let closure = graph.forward_closure(&eval_query_expr(graph, universe)?, None);
            let roots: BTreeSet<String> = eval_query_expr(graph, e)?.intersection(&closure).cloned().collect();
            let rev = graph.reverse_edges(&closure);
            bfs(&roots, *depth, |n| rev.get(n).cloned().unwrap_or_default())
        }
        QueryExpr::SomePath(a, b) => {
            let (from, to) = (eval_query_expr(graph, a)?, eval_query_expr(graph, b)?);
            graph.some_path(&from, &to).into_iter().collect()
        }
        QueryExpr::AllPaths(a, b) => {
            let (from, to) = (eval_query_expr(graph, a)?, eval_query_expr(graph, b)?);
            let fwd = graph.forward_closure(&from, None);
            let rev = graph.reverse_edges(&fwd);
            let back =
                bfs(&to.intersection(&fwd).cloned().collect(), None, |n| rev.get(n).cloned().unwrap_or_default());
            back.intersection(&fwd).cloned().collect()
        }
        QueryExpr::Kind(pattern, e) => eval_query_expr(graph, e)?
            .into_iter()
            .filter(|l| graph.targets.get(l).is_some_and(|n| pattern_matches(pattern, &n.kind)))
            .collect(),
        QueryExpr::AttrFilter(attr, pattern, e) => eval_query_expr(graph, e)?
            .into_iter()
            .filter(|l| {
                graph.targets.get(l).and_then(|n| n.attrs.get(attr)).is_some_and(|v| pattern_matches(pattern, v))
            })
            .collect(),
    })
}

/// Parse and evaluate `expr_str` against `graph`.
pub fn eval_graph_query(graph: &BuildTargetGraph, expr_str: &str) -> Result<QueryResult, RunError> {
    let expr = parse_query_expr(expr_str)?;
    if let QueryExpr::SomePath(a, b) = &expr {
        let (from, to) = (eval_query_expr(graph, a)?, eval_query_expr(graph, b)?);
        let path = graph.some_path(&from, &to);
        return Ok(QueryResult {
            targets: path.iter().cloned().collect(),
            path_order: Some(path),
        });
    }
    Ok(QueryResult {
        targets: eval_query_expr(graph, &expr)?,
        path_order: None,
    })
}

/// One label per line (path order for `somepath`, sorted otherwise).
pub fn render_query_text(result: &QueryResult) -> String {
    let labels: Vec<&String> = match &result.path_order {
        Some(p) => p.iter().collect(),
        None => result.targets.iter().collect(),
    };
    labels.iter().fold(String::new(), |mut out, l| {
        out.push_str(l);
        out.push('\n');
        out
    })
}

fn dot_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Render the subgraph induced by `result` as Graphviz DOT.
pub fn render_query_dot(graph: &BuildTargetGraph, result: &QueryResult) -> String {
    let mut out = String::from("digraph query {\n  rankdir=LR;\n  node [shape=box, fontname=\"monospace\"];\n");
    for label in &result.targets {
        let kind = graph.targets.get(label).map_or("", |n| n.kind.as_str());
        out.push_str(&format!("  \"{}\" [tooltip=\"{}\"];\n", dot_escape(label), dot_escape(kind)));
    }
    for label in &result.targets {
        for dep in graph.deps_of(label) {
            if result.targets.contains(dep) {
                out.push_str(&format!("  \"{}\" -> \"{}\";\n", dot_escape(label), dot_escape(dep)));
            }
        }
    }
    out.push_str("}\n");
    out
}

// ---------------------------------------------------------------------------------------------
// IDE project generation
// ---------------------------------------------------------------------------------------------

/// Generate a rust-analyzer `rust-project.json` straight from the workspace manifests.
///
/// Never invokes cargo, so it cannot block on the package-cache or build-directory locks. Only
/// normal/build path dependencies between workspace members become `deps`.
pub fn generate_rust_project_json(workspace_root: &Path) -> Result<serde_json::Value, RunError> {
    let root = fs::canonicalize(workspace_root)
        .map_err(|e| internal(format!("canonicalize {}: {e}", workspace_root.display())))?;
    let members = scan_workspace(&root)?;
    let abs = |rel: &str| root.join(rel).to_string_lossy().into_owned();

    // Pass 1: assign crate indices (lib first, then bin) so deps can reference them.
    let mut lib_index: BTreeMap<&str, usize> = BTreeMap::new();
    let mut next = 0usize;
    for m in &members {
        if m.lib_root.is_some() {
            lib_index.insert(m.dir.as_str(), next);
            next += 1;
        }
        if m.bin_root.is_some() {
            next += 1;
        }
    }

    let deps_json = |m: &MemberInfo, own_lib: Option<usize>| -> Vec<serde_json::Value> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        if let Some(idx) = own_lib {
            seen.insert(m.crate_name.clone());
            out.push(serde_json::json!({ "crate": idx, "name": m.crate_name }));
        }
        for d in &m.deps {
            let name = d.key.replace('-', "_");
            if d.dir == m.dir {
                continue;
            }
            if let Some(&idx) = lib_index.get(d.dir.as_str())
                && seen.insert(name.clone())
            {
                out.push(serde_json::json!({ "crate": idx, "name": name }));
            }
        }
        out
    };

    let mut crates = Vec::with_capacity(next);
    for m in &members {
        let own_lib = lib_index.get(m.dir.as_str()).copied();
        if let Some(lib) = &m.lib_root {
            let mut entry = serde_json::json!({
                "display_name": m.package_name,
                "root_module": abs(lib),
                "edition": m.edition,
                "deps": deps_json(m, None),
                "is_workspace_member": true,
                "is_proc_macro": m.proc_macro,
            });
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("cfg".into(), serde_json::json!(["debug_assertions"]));
            }
            crates.push(entry);
        }
        if let Some(bin) = &m.bin_root {
            crates.push(serde_json::json!({
                "display_name": if own_lib.is_some() { format!("{} (bin)", m.package_name) } else { m.package_name.clone() },
                "root_module": abs(bin),
                "edition": m.edition,
                "deps": deps_json(m, own_lib),
                "is_workspace_member": true,
            }));
        }
    }
    Ok(serde_json::json!({ "crates": crates }))
}

/// One entry of a Clang `compile_commands.json` database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompileCommandEntry {
    pub directory: PathBuf,
    pub file: PathBuf,
    pub arguments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
}

/// Render entries as a JSON compilation database array.
pub fn generate_compile_commands_json(entries: &[CompileCommandEntry]) -> serde_json::Value {
    serde_json::Value::Array(
        entries.iter().map(|e| serde_json::to_value(e).unwrap_or(serde_json::Value::Null)).collect(),
    )
}

// ---------------------------------------------------------------------------------------------
// Build trace recorder
// ---------------------------------------------------------------------------------------------

/// Phase of a build a span belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceSpanCategory {
    Eval,
    CacheLookup,
    Rmeta,
    Codegen,
    Link,
    Test,
    IrohFetch,
}

impl TraceSpanCategory {
    /// Stable lowercase name used as the Chrome trace `cat`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eval => "eval",
            Self::CacheLookup => "cache_lookup",
            Self::Rmeta => "rmeta",
            Self::Codegen => "codegen",
            Self::Link => "link",
            Self::Test => "test",
            Self::IrohFetch => "iroh_fetch",
        }
    }
}

/// One timed unit of build work. `deps` are ids of spans that must finish before this one starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceSpan {
    pub id: String,
    pub name: String,
    pub category: TraceSpanCategory,
    pub worker_tid: u32,
    pub start_us: u64,
    pub duration_us: u64,
    pub cache_hit: bool,
    #[serde(default)]
    pub deps: Vec<String>,
}

/// Critical-path analysis of a recorded build.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CriticalPathReport {
    /// Last span end minus first span start.
    pub total_wall_us: u64,
    /// Sum of all span durations.
    pub total_work_us: u64,
    /// Weight of the longest dependency chain.
    pub critical_path_us: u64,
    /// `total_work_us / total_wall_us` (0.0 for an empty or zero-length trace).
    pub parallelism_factor: f64,
    /// Span ids on the longest chain, in dependency order.
    pub critical_path_span_ids: Vec<String>,
    pub cache_hit_count: usize,
    pub total_spans: usize,
}

/// Collects [`TraceSpan`]s and derives critical path + Chrome/Perfetto traces.
#[derive(Debug, Clone, Default)]
pub struct BuildTraceRecorder {
    spans: Vec<TraceSpan>,
    index: HashMap<String, usize>,
}

impl BuildTraceRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a span; a later span with the same id replaces the earlier one.
    pub fn record(&mut self, span: TraceSpan) {
        if let Some(&i) = self.index.get(&span.id) {
            self.spans[i] = span;
        } else {
            self.index.insert(span.id.clone(), self.spans.len());
            self.spans.push(span);
        }
    }

    pub fn spans(&self) -> &[TraceSpan] {
        &self.spans
    }

    /// Exact longest-weighted-path DP over the span DAG (weights = durations). Unknown dependency
    /// ids are ignored; spans on dependency cycles are excluded from the chain.
    pub fn compute_critical_path(&self) -> CriticalPathReport {
        let n = self.spans.len();
        let total_work_us: u64 = self.spans.iter().map(|s| s.duration_us).sum();
        let start = self.spans.iter().map(|s| s.start_us).min().unwrap_or(0);
        let end = self.spans.iter().map(|s| s.start_us.saturating_add(s.duration_us)).max().unwrap_or(0);
        let total_wall_us = end.saturating_sub(start);

        // Kahn topological order; ready set keyed by id for deterministic tie-breaking.
        let mut indegree = vec![0usize; n];
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, span) in self.spans.iter().enumerate() {
            let preds: BTreeSet<usize> =
                span.deps.iter().filter_map(|d| self.index.get(d).copied()).filter(|&p| p != i).collect();
            indegree[i] = preds.len();
            for p in preds {
                children[p].push(i);
            }
        }
        let mut ready: BTreeSet<(&str, usize)> =
            (0..n).filter(|&i| indegree[i] == 0).map(|i| (self.spans[i].id.as_str(), i)).collect();
        let mut best = vec![0u64; n];
        let mut pred: Vec<Option<usize>> = vec![None; n];
        let mut tip: Option<usize> = None;
        while let Some((_, i)) = ready.pop_first() {
            best[i] += self.spans[i].duration_us;
            if tip.is_none_or(|t| best[i] > best[t]) {
                tip = Some(i);
            }
            for &c in &children[i] {
                // Strict `>` keeps the first (lexicographically earliest) predecessor on ties.
                if pred[c].is_none() || best[i] > best[pred[c].unwrap_or(i)] {
                    pred[c] = Some(i);
                }
                indegree[c] -= 1;
                if indegree[c] == 0 {
                    // All predecessors are final: seed this node's base weight.
                    best[c] = pred[c].map_or(0, |p| best[p]);
                    ready.insert((self.spans[c].id.as_str(), c));
                }
            }
        }

        let mut chain = Vec::new();
        let mut cur = tip;
        while let Some(i) = cur {
            chain.push(self.spans[i].id.clone());
            cur = pred[i];
        }
        chain.reverse();
        let critical_path_us = tip.map_or(0, |t| best[t]);
        let parallelism_factor = if total_wall_us == 0 {
            0.0
        } else {
            total_work_us as f64 / total_wall_us as f64
        };
        CriticalPathReport {
            total_wall_us,
            total_work_us,
            critical_path_us,
            parallelism_factor,
            critical_path_span_ids: chain,
            cache_hit_count: self.spans.iter().filter(|s| s.cache_hit).count(),
            total_spans: n,
        }
    }

    /// Chrome Trace Event Format JSON (loadable by Perfetto and `chrome://tracing`). Critical-path
    /// spans carry `cname: "terrible"` and `args.critical_path: true`.
    pub fn to_chrome_trace_json(&self) -> serde_json::Value {
        let report = self.compute_critical_path();
        let critical: BTreeSet<&str> = report.critical_path_span_ids.iter().map(String::as_str).collect();
        let mut events = vec![serde_json::json!({
            "name": "process_name", "ph": "M", "pid": TRACE_PID, "tid": 0,
            "args": { "name": "mantle build" },
        })];
        let tids: BTreeSet<u32> = self.spans.iter().map(|s| s.worker_tid).collect();
        for tid in tids {
            events.push(serde_json::json!({
                "name": "thread_name", "ph": "M", "pid": TRACE_PID, "tid": tid,
                "args": { "name": format!("worker-{tid}") },
            }));
        }
        let mut sorted: Vec<&TraceSpan> = self.spans.iter().collect();
        sorted.sort_by(|a, b| (a.start_us, &a.id).cmp(&(b.start_us, &b.id)));
        for s in sorted {
            let is_critical = critical.contains(s.id.as_str());
            let mut ev = serde_json::json!({
                "name": s.name,
                "cat": s.category.as_str(),
                "ph": "X",
                "ts": s.start_us,
                "dur": s.duration_us,
                "pid": TRACE_PID,
                "tid": s.worker_tid,
                "args": {
                    "id": s.id,
                    "cache_hit": s.cache_hit,
                    "deps": s.deps,
                    "critical_path": is_critical,
                },
            });
            if is_critical
                && let Some(obj) = ev.as_object_mut()
            {
                obj.insert("cname".into(), serde_json::json!(CRITICAL_COLOR));
            }
            events.push(ev);
        }
        serde_json::json!({
            "traceEvents": events,
            "displayTimeUnit": "ms",
            "otherData": {
                "criticalPathUs": report.critical_path_us,
                "parallelismFactor": report.parallelism_factor,
                "totalWallUs": report.total_wall_us,
                "totalWorkUs": report.total_work_us,
                "cacheHitCount": report.cache_hit_count,
                "criticalPathSpanIds": report.critical_path_span_ids,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(label: &str, kind: &str, deps: &[&str], attrs: &[(&str, &str)]) -> TargetNode {
        TargetNode {
            label: label.into(),
            kind: kind.into(),
            deps: deps.iter().map(|d| (*d).into()).collect(),
            attrs: attrs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
        }
    }

    /// app -> {store, eval}; store -> {nar, core}; eval -> core; nar -> core; tool (isolated).
    fn sample() -> BuildTargetGraph {
        BuildTargetGraph::from_nodes([
            node(
                "//apps/app:app",
                "rust_binary",
                &["//crates/store:store", "//crates/eval:eval"],
                &[("owner", "core-team")],
            ),
            node(
                "//crates/store:store",
                "rust_library",
                &["//crates/nar:nar", "//crates/core:core"],
                &[("owner", "store-team")],
            ),
            node("//crates/eval:eval", "rust_library", &["//crates/core:core"], &[("owner", "core-team")]),
            node("//crates/nar:nar", "rust_library", &["//crates/core:core"], &[]),
            node("//crates/core:core", "rust_library", &[], &[]),
            node("//nix/tool:tool", "nickel_drv", &[], &[]),
        ])
    }

    fn q(expr: &str) -> Vec<String> {
        eval_graph_query(&sample(), expr)
            .unwrap_or_else(|e| panic!("{expr}: {}", e.message()))
            .targets
            .into_iter()
            .collect()
    }

    #[test]
    fn query_wildcards_and_literals() {
        assert_eq!(q("//...").len(), 6);
        assert_eq!(q("//crates/...").len(), 4);
        assert_eq!(q("//crates/store:store"), ["//crates/store:store"]);
        assert_eq!(q("//crates/store"), ["//crates/store:store"]);
        assert_eq!(q("//crates/store:all"), ["//crates/store:store"]);
        assert_eq!(q("\"//nix/tool:tool\""), ["//nix/tool:tool"]);
        assert!(eval_graph_query(&sample(), "//nope/...").unwrap().targets.is_empty());
        assert!(eval_graph_query(&sample(), "//crates/missing:x").is_err());
    }

    #[test]
    fn query_deps_and_rdeps() {
        assert_eq!(q("deps(//apps/app:app, 1)").len(), 3);
        assert_eq!(q("deps(//apps/app:app, 0)"), ["//apps/app:app"]);
        assert_eq!(q("deps(//apps/app:app)").len(), 5);
        assert_eq!(q("rdeps(//..., //crates/nar:nar)"), ["//apps/app:app", "//crates/nar:nar", "//crates/store:store"]);
        assert_eq!(q("rdeps(//..., //crates/core:core, 1)").len(), 4);
        assert_eq!(q("rdeps(//crates/eval:eval, //crates/nar:nar)"), Vec::<String>::new());
    }

    #[test]
    fn query_paths() {
        let r = eval_graph_query(&sample(), "somepath(//apps/app:app, //crates/core:core)").unwrap();
        let order = r.path_order.as_ref().unwrap();
        assert_eq!(order.len(), 3);
        assert_eq!(order[0], "//apps/app:app");
        assert_eq!(order[2], "//crates/core:core");
        assert!(render_query_text(&r).starts_with("//apps/app:app\n"));
        assert!(q("somepath(//crates/core:core, //apps/app:app)").is_empty());
        assert_eq!(
            q("allpaths(//apps/app:app, //crates/core:core)"),
            [
                "//apps/app:app",
                "//crates/core:core",
                "//crates/eval:eval",
                "//crates/nar:nar",
                "//crates/store:store"
            ]
        );
        assert_eq!(q("allpaths(//apps/app:app, //crates/nar:nar)").len(), 3);
    }

    #[test]
    fn query_kind_and_attrfilter() {
        assert_eq!(q("kind(rust_binary, //...)"), ["//apps/app:app"]);
        assert_eq!(q("kind('rust_*', //...)").len(), 5);
        assert_eq!(q("kind(nickel, //...)"), ["//nix/tool:tool"]);
        assert_eq!(q("attrfilter(owner, core-team, //...)").len(), 2);
        assert_eq!(q("attrfilter(owner, 'store*', //...)"), ["//crates/store:store"]);
        assert!(q("attrfilter(missing, x, //...)").is_empty());
    }

    #[test]
    fn query_set_operators() {
        assert_eq!(q("//crates/core:core + //nix/...").len(), 2);
        assert_eq!(q("//crates/... union //nix/...").len(), 5);
        assert_eq!(q("//... - //crates/..."), ["//apps/app:app", "//nix/tool:tool"]);
        assert_eq!(q("//... except //crates/... except //apps/..."), ["//nix/tool:tool"]);
        assert_eq!(q("//crates/... ^ kind(rust_library, deps(//apps/app:app))").len(), 4);
        assert_eq!(q("//crates/... intersect //nix/...").len(), 0);
        // Left-associative: (a - b) + b == a.
        assert_eq!(q("//... - //nix/... + //nix/...").len(), 6);
        assert_eq!(q("//... - (//nix/... + //apps/...)").len(), 4);
        assert_eq!(q("deps(//apps/app:app) - deps(//apps/app:app, 1)").len(), 2);
    }

    #[test]
    fn query_dot_export() {
        let g = sample();
        let r = eval_graph_query(&g, "deps(//apps/app:app, 1)").unwrap();
        let dot = render_query_dot(&g, &r);
        assert!(dot.starts_with("digraph query {"));
        assert!(dot.trim_end().ends_with('}'));
        assert!(dot.contains("\"//apps/app:app\" -> \"//crates/store:store\";"));
        assert!(!dot.contains("core"));
        assert_eq!(dot.matches("->").count(), 2);
        let mut esc = BuildTargetGraph::default();
        let n = node("//a:\"q\"", "k", &[], &[]);
        esc.targets.insert(n.label.clone(), n);
        let dot = render_query_dot(&esc, &eval_graph_query(&esc, "//...").unwrap());
        assert!(dot.contains("\"//a:\\\"q\\\"\""));
    }

    #[test]
    fn query_malformed_reports_position() {
        for (bad, needle) in [
            ("", "empty query"),
            ("deps(", "end of query"),
            ("deps(//a:b", "expected `)`"),
            ("frobnicate(//...)", "unknown function `frobnicate`"),
            ("//... +", "end of query"),
            ("//... //x", "unexpected `//x`"),
            ("foo", "starting with `//`"),
            ("deps(//..., x)", "depth must be"),
            ("kind(rust_binary //...)", "expected `,`"),
            ("\"//...", "unterminated string"),
            ("(//...", "expected `)`"),
        ] {
            let err = eval_graph_query(&sample(), bad).expect_err(bad);
            assert_eq!(err.kind(), "eval");
            assert!(err.message().contains(needle), "{bad:?}: {}", err.message());
            assert!(err.message().contains("column"), "{bad:?}");
        }
        let err = eval_graph_query(&sample(), "deps(//..., x)").unwrap_err();
        assert!(err.message().contains("column 13"), "{}", err.message());
    }

    #[test]
    fn graph_json_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let g = sample();
        let p = dir.path().join("g.json");
        fs::write(&p, serde_json::to_string(&g).unwrap()).unwrap();
        assert_eq!(BuildTargetGraph::from_json_file(&p).unwrap(), g);
        let list = dir.path().join("l.json");
        fs::write(&list, serde_json::to_string(&g.targets.values().collect::<Vec<_>>()).unwrap()).unwrap();
        assert_eq!(BuildTargetGraph::from_json_file(&list).unwrap(), g);
        assert!(BuildTargetGraph::from_json_file(&dir.path().join("missing.json")).is_err());
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn synthetic_workspace_scan_and_project_json() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(
            r,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"tools/cli\"]\n\
            [workspace.package]\nedition = \"2024\"\nversion = \"1.2.3\"\n\
            [workspace.dependencies]\nbase-lib = { path = \"crates/base\" }\n",
        );
        write(
            r,
            "crates/base/Cargo.toml",
            "[package]\nname = \"base\"\nedition.workspace = true\nversion.workspace = true\n",
        );
        write(r, "crates/base/src/lib.rs", "");
        write(
            r,
            "crates/mid/Cargo.toml",
            "[package]\nname = \"mid-crate\"\nedition = \"2021\"\n\
            [dependencies]\nbase-lib = { workspace = true }\nserde = \"1\"\n\
            [dev-dependencies]\ntoolx = { path = \"../../tools/cli\" }\n",
        );
        write(r, "crates/mid/src/lib.rs", "");
        write(
            r,
            "tools/cli/Cargo.toml",
            "[package]\nname = \"cli\"\nedition = \"2021\"\n\
            [dependencies]\nmid = { path = \"../../crates/mid\", package = \"mid-crate\" }\n\
            [target.'cfg(unix)'.dependencies]\nbase = { path = \"../../crates/base\" }\n",
        );
        write(r, "tools/cli/src/main.rs", "fn main() {}");

        let g = BuildTargetGraph::from_cargo_workspace(r).unwrap();
        assert_eq!(g.targets.len(), 3);
        let cli = &g.targets["//tools/cli:cli"];
        assert_eq!(cli.kind, "rust_binary");
        assert_eq!(cli.deps, ["//crates/base:base", "//crates/mid:mid-crate"]);
        let mid = &g.targets["//crates/mid:mid-crate"];
        assert_eq!(mid.deps, ["//crates/base:base"]);
        assert_eq!(mid.attrs["dev_deps"], "//tools/cli:cli");
        assert_eq!(g.targets["//crates/base:base"].attrs["edition"], "2024");
        assert_eq!(g.targets["//crates/base:base"].attrs["version"], "1.2.3");
        let rdeps = eval_graph_query(&g, "rdeps(//..., //crates/base:base)").unwrap();
        assert_eq!(rdeps.targets.len(), 3);

        let proj = generate_rust_project_json(r).unwrap();
        let crates = proj["crates"].as_array().unwrap();
        assert_eq!(crates.len(), 3);
        let find = |name: &str| crates.iter().position(|c| c["display_name"] == name).unwrap();
        let (base, mid) = (find("base"), find("mid-crate"));
        let cli = &crates[find("cli")];
        assert!(cli["root_module"].as_str().unwrap().ends_with("tools/cli/src/main.rs"));
        let dep_names: Vec<&str> =
            cli["deps"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(dep_names, ["mid", "base"]);
        assert_eq!(crates[mid]["deps"][0], serde_json::json!({ "crate": base, "name": "base_lib" }));
        assert_eq!(crates[mid]["edition"], "2021");
        assert_eq!(crates[base]["edition"], "2024");
    }

    #[test]
    fn real_workspace_graph_and_rust_project() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let g = BuildTargetGraph::from_cargo_workspace(root).unwrap();
        assert!(g.targets.len() >= 40, "found {} crates", g.targets.len());
        let store = &g.targets["//crates/crunch-store:crunch-store"];
        assert_eq!(store.kind, "rust_library");
        assert!(store.deps.contains(&"//crates/crunch-nar:crunch-nar".to_string()));
        assert!(g.targets.contains_key("//:mantle"));
        // Query on the real graph.
        let r = eval_graph_query(&g, "rdeps(//..., //crates/crunch-nar:crunch-nar)").unwrap();
        assert!(r.targets.contains("//crates/crunch-store:crunch-store"));
        assert!(!eval_graph_query(&g, "//crates/... - //vendor/...").unwrap().targets.is_empty());

        let proj = generate_rust_project_json(root).unwrap();
        let crates = proj["crates"].as_array().unwrap();
        assert!(crates.len() >= 40);
        let mut resolved = 0;
        for c in crates {
            assert!(Path::new(c["root_module"].as_str().unwrap()).is_absolute());
            assert!(matches!(c["edition"].as_str(), Some("2015" | "2018" | "2021" | "2024")));
            for d in c["deps"].as_array().unwrap() {
                let idx = d["crate"].as_u64().unwrap() as usize;
                assert!(idx < crates.len());
                assert!(d["name"].as_str().is_some_and(|n| !n.is_empty() && !n.contains('-')));
                resolved += 1;
            }
        }
        assert!(resolved >= 40, "resolved {resolved} intra-workspace deps");
        let store_idx = crates.iter().position(|c| c["display_name"] == "crunch-store").unwrap();
        let names: Vec<&str> =
            crates[store_idx]["deps"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"crunch_nar"), "{names:?}");
    }

    #[test]
    fn compile_commands_json() {
        let entries = vec![
            CompileCommandEntry {
                directory: "/w".into(),
                file: "src/a.c".into(),
                arguments: vec!["cc".into(), "-c".into(), "src/a.c".into()],
                output: Some("build/a.o".into()),
            },
            CompileCommandEntry {
                directory: "/w".into(),
                file: "b.c".into(),
                arguments: vec!["cc".into()],
                output: None,
            },
        ];
        let json = generate_compile_commands_json(&entries);
        let arr = json.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["directory"], "/w");
        assert_eq!(arr[0]["file"], "src/a.c");
        assert_eq!(arr[0]["arguments"], serde_json::json!(["cc", "-c", "src/a.c"]));
        assert_eq!(arr[0]["output"], "build/a.o");
        assert!(arr[1].get("output").is_none());
        let back: Vec<CompileCommandEntry> = serde_json::from_value(json).unwrap();
        assert_eq!(back, entries);
        assert_eq!(generate_compile_commands_json(&[]), serde_json::json!([]));
    }

    fn span(id: &str, cat: TraceSpanCategory, tid: u32, start: u64, dur: u64, deps: &[&str]) -> TraceSpan {
        TraceSpan {
            id: id.into(),
            name: format!("span {id}"),
            category: cat,
            worker_tid: tid,
            start_us: start,
            duration_us: dur,
            cache_hit: id == "C",
            deps: deps.iter().map(|d| (*d).into()).collect(),
        }
    }

    fn diamond() -> BuildTraceRecorder {
        let mut rec = BuildTraceRecorder::new();
        // Recorded out of order on purpose: D first.
        rec.record(span("D", TraceSpanCategory::Link, 1, 110, 10, &["B", "C"]));
        rec.record(span("C", TraceSpanCategory::CacheLookup, 2, 10, 20, &["A"]));
        rec.record(span("B", TraceSpanCategory::Codegen, 1, 10, 100, &["A"]));
        rec.record(span("A", TraceSpanCategory::Eval, 1, 0, 10, &[]));
        rec
    }

    #[test]
    fn critical_path_prefers_longest_chain() {
        let report = diamond().compute_critical_path();
        assert_eq!(report.critical_path_span_ids, ["A", "B", "D"]);
        assert_eq!(report.critical_path_us, 120);
        assert_eq!(report.total_wall_us, 120);
        assert_eq!(report.total_work_us, 140);
        assert!((report.parallelism_factor - 140.0 / 120.0).abs() < 1e-9);
        assert_eq!(report.cache_hit_count, 1);
        assert_eq!(report.total_spans, 4);
        // Flip weights: the other branch wins.
        let mut rec = diamond();
        rec.record(span("C", TraceSpanCategory::Rmeta, 2, 10, 500, &["A"]));
        assert_eq!(rec.compute_critical_path().critical_path_span_ids, ["A", "C", "D"]);
        assert_eq!(rec.compute_critical_path().critical_path_us, 520);
    }

    #[test]
    fn critical_path_edge_cases() {
        let empty = BuildTraceRecorder::new().compute_critical_path();
        assert_eq!(empty.total_spans, 0);
        assert_eq!(empty.critical_path_us, 0);
        assert!(empty.critical_path_span_ids.is_empty());
        assert_eq!(empty.parallelism_factor, 0.0);

        let mut rec = BuildTraceRecorder::new();
        rec.record(span("X", TraceSpanCategory::Test, 1, 0, 5, &["ghost", "Y"]));
        rec.record(span("Y", TraceSpanCategory::Test, 1, 0, 7, &["X"])); // cycle X<->Y
        rec.record(span("Z", TraceSpanCategory::Test, 2, 0, 3, &["ghost"]));
        let r = rec.compute_critical_path();
        assert_eq!(r.critical_path_span_ids, ["Z"]);
        assert_eq!(r.critical_path_us, 3);

        // Replacing by id keeps the count stable.
        rec.record(span("Z", TraceSpanCategory::Test, 2, 0, 9, &[]));
        assert_eq!(rec.spans().len(), 3);
        assert_eq!(rec.compute_critical_path().critical_path_us, 9);
    }

    #[test]
    fn chrome_trace_schema() {
        let rec = diamond();
        let json = rec.to_chrome_trace_json();
        assert_eq!(json["displayTimeUnit"], "ms");
        assert_eq!(json["otherData"]["criticalPathUs"], 120);
        assert_eq!(json["otherData"]["criticalPathSpanIds"], serde_json::json!(["A", "B", "D"]));
        assert!(json["otherData"]["parallelismFactor"].as_f64().unwrap() > 1.0);
        let events = json["traceEvents"].as_array().unwrap();
        let complete: Vec<_> = events.iter().filter(|e| e["ph"] == "X").collect();
        assert_eq!(complete.len(), 4);
        let meta: Vec<_> = events.iter().filter(|e| e["ph"] == "M").collect();
        assert_eq!(meta.iter().filter(|e| e["name"] == "thread_name").count(), 2);
        assert!(meta.iter().any(|e| e["name"] == "process_name"));
        for e in &complete {
            assert!(e["name"].is_string() && e["cat"].is_string());
            assert!(e["ts"].is_u64() && e["dur"].is_u64());
            assert!(e["pid"].is_u64() && e["tid"].is_u64());
            assert!(e["args"]["id"].is_string());
        }
        let by_id = |id: &str| complete.iter().find(|e| e["args"]["id"] == id).unwrap();
        for id in ["A", "B", "D"] {
            assert_eq!(by_id(id)["args"]["critical_path"], true, "{id}");
            assert_eq!(by_id(id)["cname"], "terrible");
        }
        assert_eq!(by_id("C")["args"]["critical_path"], false);
        assert!(by_id("C").get("cname").is_none());
        assert_eq!(by_id("C")["args"]["cache_hit"], true);
        assert_eq!(by_id("C")["cat"], "cache_lookup");
        assert_eq!(by_id("D")["cat"], "link");
        // Events are time-ordered and the document round-trips through text.
        let ts: Vec<u64> = complete.iter().map(|e| e["ts"].as_u64().unwrap()).collect();
        assert!(ts.windows(2).all(|w| w[0] <= w[1]));
        let text = serde_json::to_string(&json).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), json);
        assert_eq!(serde_json::to_value(TraceSpanCategory::IrohFetch).unwrap(), serde_json::json!("iroh_fetch"));
    }
}
