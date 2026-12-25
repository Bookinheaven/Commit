//! Selective Tree-sitter syntactic extraction for Rust, JavaScript, TypeScript, and Python.

use crate::analysis::model::{
    EvidenceCategory, ExtractedSymbol, ImportDeclaration, Language, ParseDiagnostic, SourceRange,
    SourceSide, SymbolKind,
};
use crate::git::{ObjectId, RepoPath};
use tree_sitter::{Node, Parser};

const MAX_DIAGNOSTICS_PER_BLOB: usize = 20;
const MAX_SIGNATURE_CHARS: usize = 200;

/// Output of extracting syntactic structure from a single staged blob.
pub struct BlobExtraction {
    pub symbols: Vec<ExtractedSymbol>,
    pub imports: Vec<ImportDeclaration>,
    pub diagnostics: Vec<ParseDiagnostic>,
    pub has_syntax_errors: bool,
    pub is_empty: bool,
}

/// Extract syntactic symbols, imports, and parse diagnostics from raw staged blob bytes.
///
/// Does not retain the full source buffer in the returned structures.
pub fn extract_from_blob(
    language: Language,
    source: &[u8],
    file_path: &RepoPath,
    side: SourceSide,
    blob_oid: &ObjectId,
) -> Result<BlobExtraction, String> {
    if source.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(BlobExtraction {
            symbols: Vec::new(),
            imports: Vec::new(),
            diagnostics: Vec::new(),
            has_syntax_errors: false,
            is_empty: true,
        });
    }

    let ts_lang = match language {
        Language::Rust => tree_sitter_rust::LANGUAGE.into(),
        Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Language::Python => tree_sitter_python::LANGUAGE.into(),
        Language::Unsupported => {
            return Err("cannot parse unsupported language with Tree-sitter".to_string());
        }
    };

    let mut parser = Parser::new();
    parser.set_language(&ts_lang).map_err(|e| {
        format!(
            "failed to configure Tree-sitter for {}: {e}",
            language.as_str()
        )
    })?;

    let tree = parser.parse(source, None).ok_or_else(|| {
        format!(
            "Tree-sitter failed to produce syntax tree for {}",
            file_path.display_lossy()
        )
    })?;

    let mut ctx = ExtractContext {
        source,
        file_path,
        side,
        blob_oid,
        symbols: Vec::new(),
        imports: Vec::new(),
        diagnostics: Vec::new(),
        has_syntax_errors: false,
    };

    if std::str::from_utf8(source).is_err() {
        ctx.diagnostics.push(ParseDiagnostic {
            file_path: file_path.clone(),
            side: Some(side),
            blob_oid: Some(blob_oid.clone()),
            range: None,
            message: "source blob contains invalid UTF-8 bytes; names/signatures decoded lossily"
                .to_string(),
        });
    }

    let root = tree.root_node();
    match language {
        Language::Rust => walk_rust(&mut ctx, root, None),
        Language::JavaScript | Language::TypeScript | Language::Tsx => {
            walk_js_ts(&mut ctx, root, None)
        }
        Language::Python => walk_python(&mut ctx, root, None),
        Language::Unsupported => {}
    }

    collect_syntax_errors(&mut ctx, root);

    Ok(BlobExtraction {
        symbols: ctx.symbols,
        imports: ctx.imports,
        diagnostics: ctx.diagnostics,
        has_syntax_errors: ctx.has_syntax_errors,
        is_empty: false,
    })
}

struct ExtractContext<'a> {
    source: &'a [u8],
    file_path: &'a RepoPath,
    side: SourceSide,
    blob_oid: &'a ObjectId,
    symbols: Vec<ExtractedSymbol>,
    imports: Vec<ImportDeclaration>,
    diagnostics: Vec<ParseDiagnostic>,
    has_syntax_errors: bool,
}

impl<'a> ExtractContext<'a> {
    fn text(&self, node: Node<'_>) -> String {
        let start = node.start_byte().min(self.source.len());
        let end = node.end_byte().min(self.source.len());
        if start >= end {
            return String::new();
        }
        String::from_utf8_lossy(&self.source[start..end]).into_owned()
    }

    fn range(&self, node: Node<'_>) -> SourceRange {
        let start_line = node.start_position().row as u64 + 1;
        let end_line = node.end_position().row as u64 + 1;
        SourceRange {
            start_line,
            end_line: end_line.max(start_line),
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
        }
    }

    fn signature(&self, node: Node<'_>, body_delims: &[char]) -> String {
        let raw = self.text(node);
        let head = match body_delims.iter().filter_map(|&ch| raw.find(ch)).min() {
            Some(pos) => &raw[..pos],
            None => raw.lines().next().unwrap_or(""),
        };
        let collapsed = head.split_whitespace().collect::<Vec<_>>().join(" ");
        truncate_chars(&collapsed, MAX_SIGNATURE_CHARS)
    }

    fn push_symbol(
        &mut self,
        node: Node<'_>,
        kind: SymbolKind,
        name: String,
        parent: Option<&str>,
        body_delims: &[char],
    ) {
        if name.is_empty() {
            return;
        }
        let signature = self.signature(node, body_delims);
        let range = self.range(node);
        self.symbols.push(ExtractedSymbol {
            file_path: self.file_path.clone(),
            side: self.side,
            blob_oid: self.blob_oid.clone(),
            kind,
            name,
            signature,
            parent: parent.map(str::to_string),
            range,
            evidence_category: EvidenceCategory::SyntacticAst,
        });
    }

    fn push_import(&mut self, node: Node<'_>, module_path: String, imported_names: Vec<String>) {
        let raw_statement = truncate_chars(
            &self
                .text(node)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            MAX_SIGNATURE_CHARS,
        );
        self.imports.push(ImportDeclaration {
            file_path: self.file_path.clone(),
            side: self.side,
            blob_oid: self.blob_oid.clone(),
            module_path,
            imported_names,
            raw_statement,
            range: self.range(node),
            evidence_category: EvidenceCategory::SyntacticAst,
        });
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

fn collect_syntax_errors(ctx: &mut ExtractContext<'_>, root: Node<'_>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            ctx.has_syntax_errors = true;
            if ctx.diagnostics.len() < MAX_DIAGNOSTICS_PER_BLOB {
                let msg = if node.is_missing() {
                    format!("missing syntax token: {}", node.kind())
                } else {
                    "syntax error node in staged source".to_string()
                };
                ctx.diagnostics.push(ParseDiagnostic {
                    file_path: ctx.file_path.clone(),
                    side: Some(ctx.side),
                    blob_oid: Some(ctx.blob_oid.clone()),
                    range: Some(ctx.range(node)),
                    message: msg,
                });
            }
            continue;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
}

fn walk_rust(ctx: &mut ExtractContext<'_>, node: Node<'_>, parent: Option<&str>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "function_item" | "function_signature_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let kind = if parent.is_some() {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    ctx.push_symbol(child, kind, ctx.text(name_node), parent, &['{', ';']);
                }
            }
            "struct_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(
                        child,
                        SymbolKind::Struct,
                        ctx.text(name_node),
                        parent,
                        &['{', ';'],
                    );
                }
            }
            "enum_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(child, SymbolKind::Enum, ctx.text(name_node), parent, &['{']);
                }
            }
            "trait_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = ctx.text(name_node);
                    ctx.push_symbol(child, SymbolKind::Trait, name.clone(), parent, &['{']);
                    if let Some(body) = child.child_by_field_name("body") {
                        walk_rust(ctx, body, Some(&name));
                    }
                }
            }
            "impl_item" => {
                let impl_type = child
                    .child_by_field_name("type")
                    .map(|n| ctx.text(n))
                    .unwrap_or_default();
                let next_parent = if impl_type.is_empty() {
                    parent.map(str::to_string)
                } else {
                    Some(impl_type)
                };
                if let Some(body) = child.child_by_field_name("body") {
                    walk_rust(ctx, body, next_parent.as_deref());
                }
            }
            "type_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(
                        child,
                        SymbolKind::TypeAlias,
                        ctx.text(name_node),
                        parent,
                        &['='],
                    );
                }
            }
            "const_item" | "static_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(
                        child,
                        SymbolKind::Constant,
                        ctx.text(name_node),
                        parent,
                        &['='],
                    );
                }
            }
            "mod_item" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = ctx.text(name_node);
                    ctx.push_symbol(child, SymbolKind::Module, name.clone(), parent, &['{', ';']);
                    if let Some(body) = child.child_by_field_name("body") {
                        walk_rust(ctx, body, Some(&name));
                    } else {
                        ctx.push_import(child, name, Vec::new());
                    }
                }
            }
            "use_declaration" => {
                if let Some(arg) = child.child_by_field_name("argument") {
                    let raw_arg = ctx.text(arg);
                    let (mod_path, names) = parse_rust_use(&raw_arg);
                    ctx.push_import(child, mod_path, names);
                }
            }
            _ => {}
        }
    }
}

fn parse_rust_use(raw: &str) -> (String, Vec<String>) {
    let cleaned = raw.trim().trim_end_matches(';').trim();
    if let Some(brace_start) = cleaned.find('{')
        && let Some(brace_end) = cleaned.rfind('}')
    {
        let prefix = cleaned[..brace_start]
            .trim()
            .trim_end_matches("::")
            .to_string();
        let names = cleaned[brace_start + 1..brace_end]
            .split(',')
            .map(|s| s.split(" as ").next().unwrap_or(s).trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        return (prefix, names);
    }
    if let Some((prefix, last)) = cleaned.rsplit_once("::") {
        let name = last.split(" as ").next().unwrap_or(last).trim();
        (prefix.trim().to_string(), vec![name.to_string()])
    } else {
        (cleaned.to_string(), Vec::new())
    }
}

fn walk_js_ts(ctx: &mut ExtractContext<'_>, node: Node<'_>, parent: Option<&str>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "export_statement" => {
                walk_js_ts(ctx, child, parent);
            }
            "function_declaration" | "generator_function_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(
                        child,
                        SymbolKind::Function,
                        ctx.text(name_node),
                        parent,
                        &['{'],
                    );
                }
            }
            "class_declaration" | "abstract_class_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let name = ctx.text(name_node);
                    ctx.push_symbol(child, SymbolKind::Class, name.clone(), parent, &['{']);
                    if let Some(body) = child.child_by_field_name("body") {
                        walk_js_ts(ctx, body, Some(&name));
                    }
                }
            }
            "method_definition" | "method_signature" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(
                        child,
                        SymbolKind::Method,
                        ctx.text(name_node),
                        parent,
                        &['{', ';'],
                    );
                }
            }
            "interface_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(
                        child,
                        SymbolKind::Interface,
                        ctx.text(name_node),
                        parent,
                        &['{'],
                    );
                }
            }
            "type_alias_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(
                        child,
                        SymbolKind::TypeAlias,
                        ctx.text(name_node),
                        parent,
                        &['='],
                    );
                }
            }
            "enum_declaration" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    ctx.push_symbol(child, SymbolKind::Enum, ctx.text(name_node), parent, &['{']);
                }
            }
            "lexical_declaration" | "variable_declaration" => {
                let is_const = ctx.text(child).trim_start().starts_with("const ");
                let mut inner_cursor = child.walk();
                for decl in child.children(&mut inner_cursor) {
                    if decl.kind() == "variable_declarator"
                        && let Some(name_node) = decl.child_by_field_name("name")
                    {
                        let val_kind = decl.child_by_field_name("value").map(|n| n.kind());
                        let sym_kind =
                            if matches!(val_kind, Some("arrow_function" | "function_expression")) {
                                SymbolKind::Function
                            } else if is_const {
                                SymbolKind::Constant
                            } else {
                                SymbolKind::Variable
                            };
                        ctx.push_symbol(child, sym_kind, ctx.text(name_node), parent, &['{', ';']);
                    }
                }
            }
            "import_statement" => {
                let module_path = child
                    .child_by_field_name("source")
                    .map(|n| strip_quotes(&ctx.text(n)))
                    .unwrap_or_default();
                let mut names = Vec::new();
                collect_js_import_names(ctx, child, &mut names);
                ctx.push_import(child, module_path, names);
            }
            _ => {}
        }
    }
}

fn strip_quotes(s: &str) -> String {
    let trimmed = s.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|v| v.strip_suffix('\''))
        })
        .unwrap_or(trimmed)
        .to_string()
}

fn collect_js_import_names(ctx: &ExtractContext<'_>, node: Node<'_>, out: &mut Vec<String>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "identifier" => {
                let text = ctx.text(child);
                if !text.is_empty() {
                    out.push(text);
                }
            }
            "import_specifier" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    out.push(ctx.text(name_node));
                }
            }
            "import_clause" | "named_imports" | "namespace_import" => {
                collect_js_import_names(ctx, child, out);
            }
            _ => {}
        }
    }
}

fn walk_python(ctx: &mut ExtractContext<'_>, node: Node<'_>, parent: Option<&str>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "decorated_definition" => {
                if let Some(def) = child.child_by_field_name("definition") {
                    walk_python_single(ctx, def, parent);
                }
            }
            _ => walk_python_single(ctx, child, parent),
        }
    }
}

fn walk_python_single(ctx: &mut ExtractContext<'_>, child: Node<'_>, parent: Option<&str>) {
    match child.kind() {
        "function_definition" => {
            if let Some(name_node) = child.child_by_field_name("name") {
                let kind = if parent.is_some() {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                };
                ctx.push_symbol(child, kind, ctx.text(name_node), parent, &[':']);
            }
        }
        "class_definition" => {
            if let Some(name_node) = child.child_by_field_name("name") {
                let name = ctx.text(name_node);
                ctx.push_symbol(child, SymbolKind::Class, name.clone(), parent, &[':']);
                if let Some(body) = child.child_by_field_name("body") {
                    walk_python(ctx, body, Some(&name));
                }
            }
        }
        "expression_statement" if parent.is_none() => {
            let mut cursor = child.walk();
            for inner in child.children(&mut cursor) {
                if inner.kind() == "assignment"
                    && let Some(left) = inner.child_by_field_name("left")
                    && left.kind() == "identifier"
                {
                    let name = ctx.text(left);
                    let is_upper = name
                        .chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
                    let kind = if is_upper {
                        SymbolKind::Constant
                    } else {
                        SymbolKind::Variable
                    };
                    ctx.push_symbol(inner, kind, name, None, &['=']);
                }
            }
        }
        "import_statement" => {
            let mut names = Vec::new();
            let mut cursor = child.walk();
            for sub in child.children(&mut cursor) {
                if sub.kind() == "dotted_name" || sub.kind() == "aliased_import" {
                    let mod_name = sub
                        .child_by_field_name("name")
                        .map(|n| ctx.text(n))
                        .unwrap_or_else(|| ctx.text(sub));
                    names.push(mod_name);
                }
            }
            let first = names.first().cloned().unwrap_or_default();
            ctx.push_import(child, first, names);
        }
        "import_from_statement" => {
            let module_path = child
                .child_by_field_name("module_name")
                .map(|n| ctx.text(n))
                .unwrap_or_default();
            let mut imported = Vec::new();
            let mut cursor = child.walk();
            for sub in child.children_by_field_name("name", &mut cursor) {
                let text = sub
                    .child_by_field_name("name")
                    .map(|n| ctx.text(n))
                    .unwrap_or_else(|| ctx.text(sub));
                if !text.is_empty() {
                    imported.push(text);
                }
            }
            ctx.push_import(child, module_path, imported);
        }
        _ => {}
    }
}
