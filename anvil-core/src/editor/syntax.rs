use pcre2::bytes::Regex;
use serde_json::Value as JsonValue;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// A single syntax-highlighting pattern rule.
#[derive(Debug, Clone)]
pub struct PatternRule {
    /// Pattern strings: single pattern or a [open, close, escape?] pair.
    pub pattern: Option<PatternSpec>,
    /// Regex strings: single regex or a [open, close, escape?] pair.
    pub regex: Option<PatternSpec>,
    /// Token type(s) assigned to matches.
    pub token_type: TokenType,
    /// Optional sub-syntax reference. Either a named selector or an
    /// inline nested syntax definition (graph-resolved).
    pub syntax: Option<SubSyntaxSpec>,
}

/// How a pattern names its sub-syntax. Lite-XL grammars typically inline
/// the nested syntax via a `{"$ref": "..."}` graph reference; selectors
/// are reserved for cross-asset lookups.
#[derive(Debug, Clone)]
pub enum SubSyntaxSpec {
    /// Lookup by name in some external registry.
    Selector(String),
    /// Fully nested syntax definition, parsed in-place.
    Inline(Box<SyntaxDefinition>),
    /// The grammar's `nested` syntax with this graph node id, which may
    /// enclose the pattern that names it.
    Nested(String),
}

/// Pattern specification: single string or open/close pair with optional escape.
#[derive(Debug, Clone)]
pub enum PatternSpec {
    Single(String),
    Pair {
        open: String,
        close: String,
        escape: Option<String>,
    },
}

/// Token type: a single string or multiple strings for multi-capture patterns.
#[derive(Debug, Clone)]
pub enum TokenType {
    Single(String),
    Multi(Vec<String>),
}

impl TokenType {
    /// Convenience: returns the first type name.
    pub fn first(&self) -> &str {
        match self {
            TokenType::Single(s) => s,
            TokenType::Multi(v) => v.first().map(|s| s.as_str()).unwrap_or("normal"),
        }
    }
}

/// A complete syntax definition as loaded from a JSON asset.
#[derive(Debug, Clone)]
pub struct SyntaxDefinition {
    pub name: String,
    pub files: Vec<String>,
    pub headers: Vec<String>,
    pub comment: Option<String>,
    pub block_comment: Option<(String, String)>,
    pub patterns: Vec<PatternRule>,
    pub symbols: HashMap<String, String>,
    pub space_handling: bool,
    /// Keywords match `symbols` regardless of case, as in SQL and Ada.
    pub case_insensitive: bool,
    /// Sub-syntaxes named by graph node id through `SubSyntaxSpec::Nested`.
    pub nested: HashMap<String, SyntaxDefinition>,
}

impl Default for SyntaxDefinition {
    fn default() -> Self {
        Self {
            name: "Plain Text".into(),
            files: Vec::new(),
            headers: Vec::new(),
            comment: None,
            block_comment: None,
            patterns: Vec::new(),
            symbols: HashMap::new(),
            space_handling: true,
            case_insensitive: false,
            nested: HashMap::new(),
        }
    }
}

/// The distinct embedded-language selectors this definition references, in
/// first-appearance order (e.g. `.js` and `.css` for HTML).
pub fn collect_subsyntax_selectors(def: &SyntaxDefinition) -> Vec<String> {
    fn collect(def: &SyntaxDefinition, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        for rule in &def.patterns {
            match &rule.syntax {
                Some(SubSyntaxSpec::Selector(selector)) => {
                    if seen.insert(selector.clone()) {
                        out.push(selector.clone());
                    }
                }
                Some(SubSyntaxSpec::Inline(sub)) => collect(sub, seen, out),
                Some(SubSyntaxSpec::Nested(_)) | None => {}
            }
        }
        for sub in def.nested.values() {
            collect(sub, seen, out);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    collect(def, &mut seen, &mut out);
    out
}

/// Resolved value from the JSON graph (string, number, bool, array, object, or null).
#[derive(Debug, Clone)]
pub enum GraphValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<GraphValue>),
    Object(Vec<(String, GraphValue)>),
    /// A sub-syntax held in the graph node with this id; its value is in
    /// `ResolvedGraph::syntaxes`.
    SyntaxNode(String),
}

impl GraphValue {
    /// Get a named field from an Object.
    pub fn get(&self, key: &str) -> Option<&GraphValue> {
        match self {
            GraphValue::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Try to interpret as a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            GraphValue::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Try to interpret as an array.
    pub fn as_array(&self) -> Option<&[GraphValue]> {
        match self {
            GraphValue::Array(a) => Some(a),
            _ => None,
        }
    }
}

/// A syntax graph resolved from its root, with every sub-syntax it names
/// resolved once by node id.
#[derive(Debug, Clone)]
pub struct ResolvedGraph {
    pub root: GraphValue,
    pub syntaxes: Vec<(String, GraphValue)>,
}

/// Resolve a JSON value with `$ref` graph references into a `ResolvedGraph`.
///
/// A sub-syntax reached through a `"syntax"` reference becomes a
/// `GraphValue::SyntaxNode`, so grammars that nest a syntax inside itself
/// (brackets within brackets) resolve without unrolling.
pub fn resolve_graph(
    nodes: &serde_json::Map<String, JsonValue>,
    root: &JsonValue,
) -> Result<ResolvedGraph, String> {
    let mut resolver = GraphResolver {
        nodes,
        cache: HashMap::new(),
        in_progress: HashSet::new(),
        queued: HashSet::new(),
        queue: Vec::new(),
    };
    let root = resolver.resolve(root)?;
    let mut syntaxes = Vec::new();
    while let Some(id) = resolver.queue.pop() {
        let value = resolver.resolve_ref(&id)?;
        syntaxes.push((id, value));
    }
    Ok(ResolvedGraph { root, syntaxes })
}

struct GraphResolver<'a> {
    nodes: &'a serde_json::Map<String, JsonValue>,
    cache: HashMap<String, GraphValue>,
    in_progress: HashSet<String>,
    queued: HashSet<String>,
    queue: Vec<String>,
}

impl GraphResolver<'_> {
    fn resolve(&mut self, value: &JsonValue) -> Result<GraphValue, String> {
        if let Some(JsonValue::String(id)) = value.get("$ref") {
            return self.resolve_ref(id);
        }
        Ok(match value {
            JsonValue::Null => GraphValue::Null,
            JsonValue::Bool(b) => GraphValue::Bool(*b),
            JsonValue::Number(n) => match n.as_i64() {
                Some(i) => GraphValue::Int(i),
                None => GraphValue::Float(n.as_f64().unwrap_or(0.0)),
            },
            JsonValue::String(s) => GraphValue::Str(s.clone()),
            JsonValue::Array(items) => GraphValue::Array(
                items
                    .iter()
                    .map(|item| self.resolve(item))
                    .collect::<Result<_, _>>()?,
            ),
            JsonValue::Object(fields) => self.resolve_object(fields)?,
        })
    }

    fn resolve_ref(&mut self, id: &str) -> Result<GraphValue, String> {
        if let Some(cached) = self.cache.get(id) {
            return Ok(cached.clone());
        }
        if !self.in_progress.insert(id.to_string()) {
            return Err(format!(
                "graph node {id} contains itself outside a sub-syntax"
            ));
        }
        let node = self
            .nodes
            .get(id)
            .ok_or_else(|| format!("missing graph node {id}"))?;
        let kind = node
            .get("kind")
            .and_then(|k| k.as_str())
            .unwrap_or("object");
        let result = match (kind, node.get("values")) {
            ("array", Some(JsonValue::Array(items))) => GraphValue::Array(
                items
                    .iter()
                    .map(|item| self.resolve(item))
                    .collect::<Result<_, _>>()?,
            ),
            ("array", _) => GraphValue::Array(Vec::new()),
            (_, Some(JsonValue::Object(fields))) => self.resolve_object(fields)?,
            _ => GraphValue::Null,
        };
        self.in_progress.remove(id);
        self.cache.insert(id.to_string(), result.clone());
        Ok(result)
    }

    fn resolve_object(
        &mut self,
        fields: &serde_json::Map<String, JsonValue>,
    ) -> Result<GraphValue, String> {
        let mut resolved = Vec::with_capacity(fields.len());
        for (key, value) in fields {
            let syntax_id = value.get("$ref").and_then(JsonValue::as_str);
            let value = match syntax_id {
                Some(id) if key == "syntax" => {
                    if self.queued.insert(id.to_string()) {
                        self.queue.push(id.to_string());
                    }
                    GraphValue::SyntaxNode(id.to_string())
                }
                _ => self.resolve(value)?,
            };
            resolved.push((key.clone(), value));
        }
        Ok(GraphValue::Object(resolved))
    }
}

/// Convert a resolved `GraphValue` into a `SyntaxDefinition`.
pub fn graph_value_to_syntax(gv: &GraphValue) -> Result<SyntaxDefinition, String> {
    let mut def = SyntaxDefinition::default();

    if let Some(name) = gv.get("name").and_then(|v| v.as_str()) {
        def.name = name.to_string();
    }

    if let Some(files) = gv.get("files").and_then(|v| v.as_array()) {
        def.files = files
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }

    if let Some(headers) = gv.get("headers").and_then(|v| v.as_array()) {
        def.headers = headers
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }

    if let Some(comment) = gv.get("comment").and_then(|v| v.as_str()) {
        def.comment = Some(comment.to_string());
    }

    if let Some(bc) = gv.get("block_comment").and_then(|v| v.as_array()) {
        if bc.len() >= 2 {
            if let (Some(open), Some(close)) = (bc[0].as_str(), bc[1].as_str()) {
                def.block_comment = Some((open.to_string(), close.to_string()));
            }
        }
    }

    if let Some(GraphValue::Bool(b)) = gv.get("space_handling") {
        def.space_handling = *b;
    }

    if let Some(GraphValue::Bool(b)) = gv.get("case_insensitive") {
        def.case_insensitive = *b;
    }

    if let Some(patterns) = gv.get("patterns").and_then(|v| v.as_array()) {
        for p in patterns {
            if let Ok(rule) = parse_pattern_rule(p) {
                def.patterns.push(rule);
            }
        }
    }

    if let Some(GraphValue::Object(fields)) = gv.get("symbols") {
        for (name, val) in fields {
            if let Some(token_type) = val.as_str() {
                def.symbols.insert(name.clone(), token_type.to_string());
            }
        }
    }

    Ok(def)
}

fn parse_pattern_rule(gv: &GraphValue) -> Result<PatternRule, String> {
    let mut rule = PatternRule {
        pattern: None,
        regex: None,
        token_type: TokenType::Single("normal".into()),
        syntax: None,
    };

    if let Some(p) = gv.get("pattern") {
        rule.pattern = Some(parse_pattern_spec(p)?);
    }
    if let Some(r) = gv.get("regex") {
        rule.regex = Some(parse_pattern_spec(r)?);
    }

    if let Some(t) = gv.get("type") {
        rule.token_type = parse_token_type(t);
    }

    if let Some(s) = gv.get("syntax") {
        // A grammar names an embedded language by file extension. The
        // referenced grammar lives in another asset, so it stays a `Selector`
        // until `tokenizer::compile_for_filename` has the index to resolve it.
        match s {
            GraphValue::Str(name) => {
                rule.syntax = Some(SubSyntaxSpec::Selector(name.clone()));
            }
            GraphValue::SyntaxNode(id) => {
                rule.syntax = Some(SubSyntaxSpec::Nested(id.clone()));
            }
            GraphValue::Object(_) => {
                if let Ok(sub_def) = graph_value_to_syntax(s) {
                    rule.syntax = Some(SubSyntaxSpec::Inline(Box::new(sub_def)));
                }
            }
            _ => {}
        }
    }

    Ok(rule)
}

fn parse_pattern_spec(gv: &GraphValue) -> Result<PatternSpec, String> {
    match gv {
        GraphValue::Str(s) => Ok(PatternSpec::Single(s.clone())),
        GraphValue::Array(arr) if arr.len() >= 2 => {
            let (Some(open), Some(close)) = (arr[0].as_str(), arr[1].as_str()) else {
                return Err("pattern pair needs string open and close".into());
            };
            let escape = arr.get(2).and_then(|v| v.as_str()).map(String::from);
            Ok(PatternSpec::Pair {
                open: open.to_string(),
                close: close.to_string(),
                escape,
            })
        }
        _ => Err("pattern must be a string or an [open, close, escape?] array".into()),
    }
}

fn parse_token_type(gv: &GraphValue) -> TokenType {
    match gv {
        GraphValue::Str(s) => TokenType::Single(s.clone()),
        GraphValue::Array(arr) => {
            let types: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            if types.len() == 1 {
                TokenType::Single(types.into_iter().next().unwrap())
            } else {
                TokenType::Multi(types)
            }
        }
        _ => TokenType::Single("normal".into()),
    }
}

/// Parse a JSON source string into a full `SyntaxDefinition`.
pub fn parse_syntax_json(source: &str) -> Option<SyntaxDefinition> {
    let graph = decode_syntax_json(source)?;
    let mut def = graph_value_to_syntax(&graph.root).ok()?;
    for (id, value) in &graph.syntaxes {
        if let Ok(sub) = graph_value_to_syntax(value) {
            def.nested.insert(id.clone(), sub);
        }
    }
    Some(def)
}

/// Lightweight index entry for a syntax definition.
/// Holds only the metadata needed for file matching; the full
/// pattern rules are loaded on demand via `load_full()`.
#[derive(Debug, Clone)]
pub struct SyntaxEntry {
    pub name: String,
    pub files: Vec<String>,
    pub headers: Vec<String>,
    pub comment: Option<String>,
    pub block_comment: Option<(String, String)>,
    /// Indent width the language's canonical style mandates, used when a
    /// document's own indentation does not settle it.
    pub indent_size: Option<usize>,
    /// Path to the JSON asset for deferred full loading.
    pub asset_path: String,
}

impl SyntaxEntry {
    /// Parse the full syntax definition from the JSON asset.
    pub fn load_full(&self) -> Option<SyntaxDefinition> {
        let source = std::fs::read_to_string(&self.asset_path).ok()?;
        parse_syntax_json(&source)
    }
}

/// Build a lightweight index of syntax definitions without parsing pattern rules.
///
/// Resolves only the metadata fields (name, files, headers, comment,
/// block_comment, indent_size) from the graph, skipping the expensive patterns and symbols.
pub fn load_syntax_index(datadir: &str) -> Vec<SyntaxEntry> {
    let syntax_dir = std::path::Path::new(datadir).join("assets").join("syntax");
    let entries = match std::fs::read_dir(&syntax_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    let metadata_keys: &[&str] = &[
        "name",
        "files",
        "headers",
        "comment",
        "block_comment",
        "indent_size",
    ];

    let mut index = Vec::new();
    for path in paths {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext != "json" {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(decoded) = serde_json::from_str::<JsonValue>(&source) else {
            continue;
        };

        let payload = decoded.get("syntax").unwrap_or(&decoded);
        let graph = payload.get("graph");
        let root = payload
            .get("root")
            .or_else(|| graph.and_then(|g| g.get("root")));

        // Resolve only the metadata fields from the root node.
        let meta = if let (Some(graph), Some(root)) = (graph, root) {
            let Some(nodes) = graph.get("nodes").and_then(|n| n.as_object()) else {
                continue;
            };
            resolve_metadata_fields(nodes, root, metadata_keys)
        } else {
            // Flat layout: payload is the object itself.
            let nodes = serde_json::Map::new();
            resolve_metadata_fields(&nodes, payload, metadata_keys)
        };

        let name = meta
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }

        let files = meta
            .get("files")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let headers = meta
            .get("headers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let comment = meta
            .get("comment")
            .and_then(|v| v.as_str())
            .map(String::from);

        let block_comment = meta
            .get("block_comment")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                if arr.len() >= 2 {
                    let open = arr[0].as_str()?;
                    let close = arr[1].as_str()?;
                    Some((open.to_string(), close.to_string()))
                } else {
                    None
                }
            });

        let indent_size = meta
            .get("indent_size")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n > 0);

        let asset_path = path.to_string_lossy().to_string();

        index.push(SyntaxEntry {
            name,
            files,
            headers,
            comment,
            block_comment,
            indent_size,
            asset_path,
        });
    }
    index
}

/// Resolve only the named fields from a graph root, returning a flat JSON
/// object with just those keys. Skips expensive fields like patterns/symbols.
fn resolve_metadata_fields(
    nodes: &serde_json::Map<String, JsonValue>,
    root: &JsonValue,
    keys: &[&str],
) -> JsonValue {
    // Dereference the root $ref to get the values object.
    let root_values = if let Some(ref_id) = root.get("$ref").and_then(|v| v.as_str()) {
        nodes
            .get(ref_id)
            .and_then(|node| node.get("values"))
            .and_then(|v| v.as_object())
    } else {
        root.as_object()
    };

    let Some(values) = root_values else {
        return JsonValue::Object(serde_json::Map::new());
    };

    let mut result = serde_json::Map::new();
    for &key in keys {
        let Some(val) = values.get(key) else {
            continue;
        };
        // Resolve one level of $ref for array fields (files, headers, block_comment).
        let resolved = resolve_shallow_ref(nodes, val);
        result.insert(key.to_string(), resolved);
    }
    JsonValue::Object(result)
}

/// Resolve a single `$ref` to its leaf values without recursing into nested objects.
fn resolve_shallow_ref(nodes: &serde_json::Map<String, JsonValue>, value: &JsonValue) -> JsonValue {
    if let Some(ref_id) = value.get("$ref").and_then(|v| v.as_str()) {
        let Some(node) = nodes.get(ref_id) else {
            return JsonValue::Null;
        };
        let kind = node
            .get("kind")
            .and_then(|k| k.as_str())
            .unwrap_or("object");
        let Some(values) = node.get("values") else {
            return JsonValue::Null;
        };
        if kind == "array" {
            if let JsonValue::Array(arr) = values {
                // Resolve each element one level deep.
                let items: Vec<JsonValue> =
                    arr.iter().map(|v| resolve_shallow_ref(nodes, v)).collect();
                JsonValue::Array(items)
            } else {
                JsonValue::Array(Vec::new())
            }
        } else {
            values.clone()
        }
    } else {
        value.clone()
    }
}

thread_local! {
    /// Compiled form of each `files` pattern, keyed by its source text. The
    /// bundled grammars contribute a couple hundred distinct patterns, and
    /// filename matching runs on every document open, comment-toggle, and
    /// status-bar refresh, so the regex compiler runs once per pattern.
    static FILE_PATTERNS: RefCell<HashMap<String, Option<Regex>>> =
        RefCell::new(HashMap::new());
}

/// Whether `filename` satisfies one `files` entry.
///
/// A `files` entry is a Lua pattern anchored on the filename's tail, such as
/// `%.html?$`, `%.php%d?$`, or `CMakeLists%.txt$`, so it is matched the same
/// way the grammar's own patterns are rather than compared as a literal
/// suffix.
fn file_pattern_matches(pattern: &str, filename: &str) -> bool {
    FILE_PATTERNS.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache
            .entry(pattern.to_string())
            .or_insert_with(|| crate::editor::tokenizer::compile_lua_pattern(pattern))
            .as_ref()
            .and_then(|re| re.is_match(filename.as_bytes()).ok())
            .unwrap_or(false)
    })
}

/// Match a `SyntaxEntry` to a filename by checking `files` patterns.
pub fn match_syntax_entry<'a>(
    filename: &str,
    entries: &'a [SyntaxEntry],
) -> Option<&'a SyntaxEntry> {
    entries.iter().find(|entry| {
        entry
            .files
            .iter()
            .any(|pattern| file_pattern_matches(pattern, filename))
    })
}

/// Load all syntax definitions from JSON files in `{datadir}/assets/syntax/`.
pub fn load_syntax_assets(datadir: &str) -> Vec<SyntaxDefinition> {
    let syntax_dir = std::path::Path::new(datadir).join("assets").join("syntax");
    let entries = match std::fs::read_dir(&syntax_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    let mut defs = Vec::new();
    for path in paths {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if ext != "json" {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(def) = parse_syntax_json(&source) {
            defs.push(def);
        }
    }
    defs
}

/// Resolve a syntax asset's JSON source into its graph.
fn decode_syntax_json(source: &str) -> Option<ResolvedGraph> {
    let decoded = serde_json::from_str::<JsonValue>(source).ok()?;
    let payload = decoded.get("syntax").unwrap_or(&decoded);
    // Some grammars nest `root` inside `graph` (`graph.root`); others put
    // it as a sibling (`graph` + `root`). Accept either layout.
    let graph = payload.get("graph");
    let root = payload
        .get("root")
        .or_else(|| graph.and_then(|g| g.get("root")));
    if let (Some(graph), Some(root)) = (graph, root) {
        let nodes = graph.get("nodes").and_then(|n| n.as_object())?;
        resolve_graph(nodes, root).ok()
    } else {
        resolve_graph(&serde_json::Map::new(), payload).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_graph_simple_ref() {
        let json: JsonValue = serde_json::from_str(
            r#"{"nodes": {"1": {"kind": "object", "values": {"name": "Test"}}}, "root": {"$ref": "1"}}"#,
        ).unwrap();
        let nodes = json.get("nodes").unwrap().as_object().unwrap();
        let root = json.get("root").unwrap();
        let graph = resolve_graph(nodes, root).unwrap();
        assert_eq!(graph.root.get("name").unwrap().as_str(), Some("Test"));
    }

    #[test]
    fn resolve_graph_keeps_a_self_nesting_syntax_whole() {
        // Node 2 is a bracket rule whose sub-syntax (node 3) holds node 2 again.
        let json: JsonValue = serde_json::from_str(
            r#"{"nodes": {
                "1": {"kind": "object", "values": {"name": "T", "patterns": {"$ref": "4"}}},
                "2": {"kind": "object", "values": {"pattern": "x", "syntax": {"$ref": "3"}}},
                "3": {"kind": "object", "values": {"patterns": {"$ref": "4"}}},
                "4": {"kind": "array", "values": [{"$ref": "2"}]}
            }, "root": {"$ref": "1"}}"#,
        )
        .unwrap();
        let nodes = json.get("nodes").unwrap().as_object().unwrap();
        let graph = resolve_graph(nodes, json.get("root").unwrap()).unwrap();
        let (id, inner) = &graph.syntaxes[0];
        assert_eq!(id, "3");
        let inner_rule = &inner.get("patterns").unwrap().as_array().unwrap()[0];
        assert!(matches!(inner_rule.get("syntax"), Some(GraphValue::SyntaxNode(n)) if n == "3"));
    }

    #[test]
    fn resolve_graph_rejects_a_cycle_outside_a_sub_syntax() {
        let json: JsonValue = serde_json::from_str(
            r#"{"nodes": {"1": {"kind": "array", "values": [{"$ref": "1"}]}}, "root": {"$ref": "1"}}"#,
        )
        .unwrap();
        let nodes = json.get("nodes").unwrap().as_object().unwrap();
        assert!(resolve_graph(nodes, json.get("root").unwrap()).is_err());
    }

    fn data_dir() -> String {
        // Tests run from the workspace or crate root; find data/ relative to the repo.
        for candidate in ["data", "../data"] {
            if std::path::Path::new(candidate)
                .join("assets/syntax")
                .is_dir()
            {
                return candidate.to_string();
            }
        }
        panic!("cannot locate data/ directory");
    }

    #[test]
    fn load_syntax_assets_finds_files() {
        let defs = load_syntax_assets(&data_dir());
        assert!(
            !defs.is_empty(),
            "should find at least one syntax definition"
        );
        let rust = defs.iter().find(|d| d.name == "Rust");
        assert!(rust.is_some(), "should find Rust syntax");
        let rust = rust.unwrap();
        assert!(!rust.files.is_empty());
        assert!(!rust.patterns.is_empty());
        assert!(!rust.symbols.is_empty());
        assert!(rust.comment.is_some());
    }

    #[test]
    fn plain_text_syntax_default() {
        let def = SyntaxDefinition::default();
        assert_eq!(def.name, "Plain Text");
        assert!(def.patterns.is_empty());
        assert!(def.symbols.is_empty());
    }

    #[test]
    fn every_bundled_grammar_rule_parses() {
        fn check(gv: &GraphValue, file: &str, failures: &mut Vec<String>) {
            match gv {
                GraphValue::Object(fields) => {
                    if let Some(patterns) = gv.get("patterns").and_then(|v| v.as_array()) {
                        for p in patterns {
                            if let Err(e) = parse_pattern_rule(p) {
                                failures.push(format!("{file}: {e}"));
                            }
                        }
                    }
                    for (_, v) in fields {
                        check(v, file, failures);
                    }
                }
                GraphValue::Array(items) => {
                    for v in items {
                        check(v, file, failures);
                    }
                }
                _ => {}
            }
        }
        let dir = std::path::Path::new(&data_dir()).join("assets/syntax");
        let mut failures = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let source = std::fs::read_to_string(&path).unwrap();
            let file = path.display().to_string();
            let graph = decode_syntax_json(&source).unwrap_or_else(|| panic!("{file} decodes"));
            check(&graph.root, &file, &mut failures);
            for (_, value) in &graph.syntaxes {
                check(value, &file, &mut failures);
            }
        }
        assert!(failures.is_empty(), "malformed rules: {failures:#?}");
    }

    #[test]
    fn parse_pattern_spec_single() {
        let gv = GraphValue::Str("%w+".into());
        let spec = parse_pattern_spec(&gv).unwrap();
        assert!(matches!(spec, PatternSpec::Single(s) if s == "%w+"));
    }

    #[test]
    fn parse_pattern_spec_pair() {
        let gv = GraphValue::Array(vec![
            GraphValue::Str("\"".into()),
            GraphValue::Str("\"".into()),
            GraphValue::Str("\\".into()),
        ]);
        let spec = parse_pattern_spec(&gv).unwrap();
        match spec {
            PatternSpec::Pair {
                open,
                close,
                escape,
            } => {
                assert_eq!(open, "\"");
                assert_eq!(close, "\"");
                assert_eq!(escape, Some("\\".into()));
            }
            _ => panic!("expected Pair"),
        }
    }

    #[test]
    fn csv_syntax_parses_correctly() {
        let defs = load_syntax_assets(&data_dir());
        let csv = defs.iter().find(|d| d.name == "CSV");
        assert!(csv.is_some());
        let csv = csv.unwrap();
        assert!(csv.files.iter().any(|f| f.contains("csv")));
        assert!(!csv.patterns.is_empty());
    }

    #[test]
    fn load_syntax_index_finds_entries() {
        let entries = load_syntax_index(&data_dir());
        assert!(!entries.is_empty(), "should find at least one syntax entry");
        let rust = entries.iter().find(|e| e.name == "Rust");
        assert!(rust.is_some(), "should find Rust entry");
        let rust = rust.unwrap();
        assert!(!rust.files.is_empty());
        assert!(rust.comment.is_some());
        assert!(!rust.asset_path.is_empty());
    }

    #[test]
    fn load_syntax_index_reads_language_indent_size() {
        let entries = load_syntax_index(&data_dir());
        let indent_of = |name: &str| {
            entries
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| e.indent_size)
        };
        assert_eq!(indent_of("Gossamer"), Some(4));
        assert_eq!(indent_of("Rust"), Some(4));
        assert_eq!(indent_of("Python"), Some(4));
        assert_eq!(indent_of("Lua"), None);
    }

    #[test]
    fn syntax_entry_load_full_produces_definition() {
        let entries = load_syntax_index(&data_dir());
        let rust = entries.iter().find(|e| e.name == "Rust").unwrap();
        let def = rust.load_full();
        assert!(def.is_some(), "load_full should parse the JSON asset");
        let def = def.unwrap();
        assert_eq!(def.name, "Rust");
        assert!(!def.patterns.is_empty());
        assert!(!def.symbols.is_empty());
    }

    #[test]
    fn match_syntax_entry_finds_rust() {
        let entries = load_syntax_index(&data_dir());
        let matched = match_syntax_entry("main.rs", &entries);
        assert!(matched.is_some());
        assert_eq!(matched.unwrap().name, "Rust");
    }

    #[test]
    fn match_syntax_entry_finds_gossamer() {
        let entries = load_syntax_index(&data_dir());
        let matched = match_syntax_entry("hello.gos", &entries);
        assert!(
            matched.is_some(),
            "gossamer.json must register `.gos` files"
        );
        let entry = matched.unwrap();
        assert_eq!(entry.name, "Gossamer");
        let def = entry.load_full().expect("gossamer.json must load_full");
        assert_eq!(
            def.symbols.get("defer").map(String::as_str),
            Some("keyword")
        );
        assert_eq!(def.symbols.get("fn").map(String::as_str), Some("keyword"));
        assert_eq!(
            def.symbols.get("Sender").map(String::as_str),
            Some("keyword2")
        );
    }

    #[test]
    fn gossamer_block_comment_spans_lines() {
        // A `/* ... */` block comment that spans two lines should:
        //   line 1: end with state pointing at the open block-comment pair.
        //   line 2: start in that state, consume the leading text up to and
        //           including `*/`, then return to no-state.
        let entries = load_syntax_index(&data_dir());
        let entry = match_syntax_entry("multi.gos", &entries).expect("gossamer entry");
        let def = entry.load_full().expect("load_full");
        let compiled = crate::editor::tokenizer::compile_from_definition(&def)
            .expect("compile gossamer syntax");
        let (l1_toks, l1_state) =
            crate::editor::tokenizer::tokenize_line_with_state(&compiled, "/* hello", &[]);
        assert!(
            !l1_state.is_empty(),
            "line 1 should end inside the open block comment"
        );
        // First line tokens should include the `/* hello` body as a comment.
        let joined: String = l1_toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(joined, "/* hello");
        let comment_count = l1_toks
            .iter()
            .filter(|t| t.token_type.as_ref() == "comment")
            .count();
        assert!(
            comment_count >= 1,
            "line 1 should emit a comment token, got {l1_toks:?}"
        );
        let (l2_toks, l2_state) =
            crate::editor::tokenizer::tokenize_line_with_state(&compiled, " world */ x", &l1_state);
        assert!(l2_state.is_empty(), "line 2 should close the block comment");
        let l2_joined: String = l2_toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(l2_joined, " world */ x");
        // The leading ` world */` portion should be a single comment run.
        let first_tok = &l2_toks[0];
        assert_eq!(first_tok.token_type.as_ref(), "comment");
        assert!(
            first_tok.text.contains("*/"),
            "first token should reach `*/`, got {first_tok:?}"
        );
    }

    #[test]
    fn gossamer_tokenize_pipe_does_not_hang() {
        // Regression: an unescaped `|` in the pipe pattern compiled into
        // the regex `|>` (alternation between empty and `>`), which
        // matched zero-width at every byte and froze the tokenizer.
        let entries = load_syntax_index(&data_dir());
        let entry = match_syntax_entry("pipe.gos", &entries).expect("gossamer entry");
        let def = entry.load_full().expect("load_full");
        let compiled = crate::editor::tokenizer::compile_from_definition(&def)
            .expect("compile gossamer syntax");
        let line = "let n = 3i64 |> double |> add(10i64) |> clamp(0i64, 100i64)";
        let toks = crate::editor::tokenizer::tokenize_line(&compiled, line);
        assert!(!toks.is_empty());
        // The full line must round-trip through the token stream; if the
        // tokenizer ever stalls or skips bytes we'll see a length mismatch
        // before the test times out.
        let joined: String = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(joined, line);
    }

    #[test]
    fn gossamer_covers_0_65_surface() {
        // Gossamer 0.65.1 (see the 0.65.0 changelog entry): `arena` blocks,
        // `package` reserved, `cohort`/`comptime`/`newtype`/`packed`
        // keywords, interpolated and triple-quoted strings, wrapping
        // arithmetic (`+%`, `-%`, `*%`), attributes, and raw strings.
        // Rust-only `dyn`/`ref`/`str` must be gone.
        let entries = load_syntax_index(&data_dir());
        let entry = match_syntax_entry("mem.gos", &entries).expect("gossamer entry");
        let def = entry.load_full().expect("load_full");
        for kw in ["arena", "package"] {
            assert_eq!(
                def.symbols.get(kw).map(String::as_str),
                Some("keyword"),
                "{kw} must be a keyword"
            );
        }
        // 0.65.0 contextual keywords (SPEC.md §2.4).
        for kw in ["cohort", "comptime", "newtype", "packed"] {
            assert_eq!(
                def.symbols.get(kw).map(String::as_str),
                Some("keyword"),
                "{kw} must be a keyword"
            );
        }
        for ty in [
            "Rc",
            "Weak",
            "JoinHandle",
            "Fn",
            "FnMut",
            "FnOnce",
            "RwLock",
            "Map",
            "Set",
            "Deque",
            "Queue",
            "Stack",
            "MinHeap",
            "MaxHeap",
            "MutexCell",
            "DynValue",
        ] {
            assert_eq!(
                def.symbols.get(ty).map(String::as_str),
                Some("keyword2"),
                "{ty} must be a type symbol"
            );
        }
        for absent in ["dyn", "ref", "str"] {
            assert!(
                !def.symbols.contains_key(absent),
                "`{absent}` is Rust-only, not Gossamer"
            );
        }
        // Retired spellings Gossamer rejects with a rename hint, and the
        // declined detached `go`.
        for retired in ["HashMap", "HashSet", "VecDeque", "LinkedList", "go"] {
            assert!(
                !def.symbols.contains_key(retired),
                "`{retired}` is not a Gossamer name"
            );
        }
        let compiled = crate::editor::tokenizer::compile_from_definition(&def)
            .expect("compile gossamer syntax");
        let attr_line = "#[derive(Clone, PartialEq, Debug)]";
        let toks = crate::editor::tokenizer::tokenize_line(&compiled, attr_line);
        assert!(
            toks.iter()
                .any(|t| t.token_type.as_ref() == "keyword" && t.text.starts_with("#[")),
            "attribute should tokenize as keyword, got {toks:?}"
        );
        let joined: String = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(joined, attr_line);
        // 0.65.0 interpolated strings tokenize whole, `f"..."` like `b"..."`.
        let fstr_line = r#"let s = f"hi {name}!" + b"x""#;
        let toks = crate::editor::tokenizer::tokenize_line(&compiled, fstr_line);
        let strings: Vec<_> = toks
            .iter()
            .filter(|t| t.token_type.as_ref() == "string")
            .map(|t| t.text.trim_start())
            .collect();
        assert_eq!(
            strings,
            vec!["f\"hi {name}!\"", r#"b"x""#],
            "f-strings should tokenize whole, got {toks:?}"
        );
        // 0.65.0 triple-quoted strings (plain and interpolated) tokenize
        // whole, like `b"..."` and the raw strings do. (Each on its own
        // line: the editor tokenizes line-by-line, and a second pair
        // later on a line that already closed one pair hits a pre-existing
        // pair-state quirk in the tokenizer, not the grammar — `f"""a"""`
        // alone tokenizes whole.)
        let toks: Vec<_> = ["let t = \"\"\"inline\"\"\"", "let u = f\"\"\"n = {n}\"\"\""]
            .iter()
            .flat_map(|l| crate::editor::tokenizer::tokenize_line(&compiled, l))
            .collect();
        let strings: Vec<_> = toks
            .iter()
            .filter(|t| t.token_type.as_ref() == "string")
            .map(|t| t.text.trim_start())
            .collect();
        assert_eq!(
            strings,
            vec!["\"\"\"inline\"\"\"", "f\"\"\"n = {n}\"\"\""],
            "triple-quoted strings should tokenize whole, got {toks:?}"
        );
        // 0.65.0 wrapping arithmetic: `+%`/`-%`/`*%` are operators, and
        // plain `+`/`-` still are.
        let wrap_line = "let w = a +% b -% c *% d + e - f";
        let toks = crate::editor::tokenizer::tokenize_line(&compiled, wrap_line);
        for op in ["+%", "-%", "*%", "+", "-"] {
            assert!(
                toks.iter()
                    .any(|t| t.token_type.as_ref() == "operator" && t.text.trim_start() == op),
                "`{op}` should tokenize as operator, got {toks:?}"
            );
        }
        let joined: String = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(joined, wrap_line);
        let raw_line = r##"let p = r"C:\no\escape" + r#"has "quotes""#"##;
        let toks = crate::editor::tokenizer::tokenize_line(&compiled, raw_line);
        // Leading whitespace folds into the following token's text.
        let strings: Vec<_> = toks
            .iter()
            .filter(|t| t.token_type.as_ref() == "string")
            .map(|t| t.text.trim_start())
            .collect();
        assert_eq!(
            strings,
            vec!["r\"C:\\no\\escape\"", r##"r#"has "quotes""#"##],
            "raw strings should tokenize whole, got {toks:?}"
        );
        let joined: String = toks.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(joined, raw_line);
    }

    #[test]
    fn match_syntax_entry_handles_lua_pattern_files_entries() {
        // `files` entries are Lua patterns, not literal suffixes: `?` makes
        // the preceding element optional, `%d` is a digit class, `[...]+` a
        // repeated set, and a pattern may name a whole filename.
        let entries = load_syntax_index(&data_dir());
        for (filename, expected) in [
            ("index.html", "HTML"),
            ("page.htm", "HTML"),
            ("index.php", "PHP"),
            ("index.php3", "PHP"),
            ("CMakeLists.txt", "CMake"),
            ("meson.build", "Meson"),
            ("Dockerfile.dev", "Dockerfile"),
            ("app.d.ts", "TypeScript"),
            ("main.c++", "C++"),
            ("main.h++", "C++"),
        ] {
            let matched = match_syntax_entry(filename, &entries);
            assert_eq!(
                matched.map(|e| e.name.as_str()),
                Some(expected),
                "{filename} should match {expected}"
            );
        }
    }

    #[test]
    fn match_syntax_entry_returns_none_for_unknown() {
        let entries = load_syntax_index(&data_dir());
        let matched = match_syntax_entry("file.zzzzz_unknown", &entries);
        assert!(matched.is_none());
    }

    #[test]
    fn csproj_and_fsproj_match_xml() {
        let entries = load_syntax_index(&data_dir());
        for filename in &["foo.csproj", "foo.fsproj", "foo.vbproj", "foo.xaml"] {
            let matched = match_syntax_entry(filename, &entries);
            assert!(matched.is_some(), "{filename} should match a syntax entry");
            assert_eq!(
                matched.unwrap().name,
                "XML",
                "{filename} should match XML syntax"
            );
            let def = matched.unwrap().load_full();
            assert!(def.is_some(), "XML syntax should load_full for {filename}");
            let compiled = crate::editor::tokenizer::compile_from_definition(&def.unwrap());
            assert!(compiled.is_ok(), "XML syntax should compile for {filename}");
        }
    }

    #[test]
    fn xml_syntax_tokenizes_csproj_content() {
        let entries = load_syntax_index(&data_dir());
        let entry = match_syntax_entry("MyApp.csproj", &entries).expect("should match XML");
        let def = entry.load_full().expect("should load");
        let compiled =
            crate::editor::tokenizer::compile_from_definition(&def).expect("should compile");
        let line = r#"  <PropertyGroup>"#;
        let toks = crate::editor::tokenizer::tokenize_line(&compiled, line);
        assert!(!toks.is_empty(), "should produce tokens for XML line");
        let has_non_normal = toks.iter().any(|t| t.token_type.as_ref() != "normal");
        assert!(
            has_non_normal,
            "XML tokenizer should color at least one token in '{line}', got {toks:?}"
        );
    }

    #[test]
    fn xml_tokenizes_full_csproj_multiline() {
        // Regression: Lua's `%f[set]` frontier was previously translated
        // to a bare `(?=[set])` lookahead, which let the XML "text between
        // tags" pair pattern (`%f[^>][^<]`, type "normal") fire right
        // after a `<`. The result was that tag names, attributes, and
        // operators all rendered as plain text in csproj / fsproj /
        // vbproj / .xml files — i.e. no visible highlighting at all.
        let entries = load_syntax_index(&data_dir());
        let entry = match_syntax_entry("MyApp.csproj", &entries).expect("should match XML");
        let def = entry.load_full().expect("should load");
        let compiled =
            crate::editor::tokenizer::compile_from_definition(&def).expect("should compile");
        let csproj = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFramework>net8.0</TargetFramework>\n  </PropertyGroup>\n</Project>";
        let mut state: Vec<u8> = Vec::new();
        let mut all_types: std::collections::HashSet<String> = std::collections::HashSet::new();
        for line in csproj.lines() {
            let (toks, end) =
                crate::editor::tokenizer::tokenize_line_with_state(&compiled, line, &state);
            for t in &toks {
                all_types.insert(t.token_type.to_string());
            }
            state = end;
        }
        // A correctly tokenized csproj produces at least these token
        // kinds: tag names (`function`), attribute name (`keyword`),
        // attribute value (`string`), and angle-bracket / equals
        // delimiters (`operator`). When the frontier pattern is broken
        // the body collapses to a single `normal` run.
        for expected in ["function", "keyword", "string", "operator"] {
            assert!(
                all_types.contains(expected),
                "expected token type {expected} not found; got {all_types:?}"
            );
        }
    }

    #[test]
    fn parse_syntax_json_roundtrip() {
        let entries = load_syntax_index(&data_dir());
        let entry = entries.first().unwrap();
        let source = std::fs::read_to_string(&entry.asset_path).unwrap();
        let def = parse_syntax_json(&source);
        assert!(def.is_some());
        assert_eq!(def.unwrap().name, entry.name);
    }

    #[test]
    fn makefile_filenames_match() {
        let entries = load_syntax_index(&data_dir());
        for filename in &[
            "Makefile",
            "makefile",
            "GNUmakefile",
            "rules.mk",
            "build.mak",
        ] {
            let matched = match_syntax_entry(filename, &entries);
            assert!(matched.is_some(), "{filename} should match a syntax entry");
            assert_eq!(
                matched.unwrap().name,
                "Makefile",
                "{filename} should match Makefile syntax"
            );
        }
    }

    #[test]
    fn makefile_syntax_tokenizes_content() {
        let entries = load_syntax_index(&data_dir());
        let entry = match_syntax_entry("Makefile", &entries).expect("Makefile should match");
        let def = entry.load_full().expect("makefile.json should load");
        let compiled =
            crate::editor::tokenizer::compile_from_definition(&def).expect("should compile");
        let content = "# build targets\nall: main.o\n\tgcc -o app main.o\n\nCC := gcc\nINCLUDE = $(CC) -I./include\n";
        let mut state: Vec<u8> = Vec::new();
        let mut all_types: std::collections::HashSet<String> = std::collections::HashSet::new();
        for line in content.lines() {
            let (toks, end) =
                crate::editor::tokenizer::tokenize_line_with_state(&compiled, line, &state);
            for t in &toks {
                all_types.insert(t.token_type.to_string());
            }
            state = end;
        }
        assert!(
            all_types.contains("comment"),
            "Makefile tokenizer should produce comment tokens; got {all_types:?}"
        );
        assert!(
            all_types.contains("function"),
            "Makefile tokenizer should produce function tokens for targets; got {all_types:?}"
        );
        assert!(
            all_types.contains("keyword2"),
            "Makefile tokenizer should produce keyword2 tokens for variable refs; got {all_types:?}"
        );
    }
}
