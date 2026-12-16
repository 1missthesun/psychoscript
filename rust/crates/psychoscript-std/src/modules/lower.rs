//! Lowering an ES module into what the module runtime evaluates: a factory over (exports, runtime, id).
//!
//! The work is textual, over the spans oxc gives, so every position reported stays that of the original source: a
//! single-line prologue ends with a newline (reported via `prologue_lines` / `CompileOptions::line_offset`), edits
//! preserve newlines, and the `PositionMap` lowering records (`positions` / `CompileOptions::positions`) turns back
//! the columns an edit moves and reports the prologue's code at the declaration each part of it comes from. A module
//! body is wrapped in a factory. Imports become calls on the runtime, exports become live getters, and references to
//! imported bindings become property reads on the namespace of the module that declares them.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{ParseOptions, Parser, ParserReturn};
use oxc_semantic::{ScopeFlags, Scoping, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType, Span};
use psychoscript::{Diagnostic, DiagnosticKind, PositionMap, Runtime};

use super::{ImportKind, ModuleError};

/// Deepest AST nesting a module may have during lowering (same 2,000-level ceiling as `psychoscript`'s
/// compiler, and here also counting `TSType` nodes and `ParenthesizedExpression`s since lowering keeps parens).
const MAX_NESTING: u32 = 2_000;

/// One static import of a module: the specifier and what the module asks for it to be.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct StaticImport {
    pub specifier: String,
    pub kind: ImportKind,
}

/// What a module declares before anything is lowered: its runtime imports, whether it awaits at the top level,
/// and whether it exports anything.
#[derive(Debug, Clone)]
pub(crate) struct StaticAnalysis {
    pub static_imports: Vec<StaticImport>,
    pub local_has_tla: bool,
    /// Kept for a caller that inspects a module before lowering it.
    #[allow(dead_code)]
    pub has_exports: bool,
}

/// How a lowered program is wrapped: a module is a factory the runtime calls, an entry is a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LowerKind {
    Module { has_tla: bool },
    Entry,
}

/// A lowered module or entry, with what discovery needs to know about it.
#[derive(Debug, Clone)]
pub(crate) struct LoweredCode {
    pub code: String,
    /// Wrapper lines prepended before the body, subtracted when reporting a position.
    pub prologue_lines: u32,
    /// How `code`'s positions map to the source, so each is reported where it is written.
    pub positions: PositionMap,
    pub static_imports: Vec<String>,
    /// Kept for a caller that inspects lowered code without compiling it.
    #[allow(dead_code)]
    pub local_has_tla: bool,
    /// Kept for a caller that inspects lowered code without compiling it.
    #[allow(dead_code)]
    pub has_exports: bool,
}

/// What the analysis of a module needs, without lowering it.
pub(crate) fn analyze_module(
    runtime: &Runtime,
    code: &str,
    name: &str,
    typescript: bool,
) -> Result<StaticAnalysis, ModuleError> {
    runtime
        .with_compile_stack(code, typescript, || {
            analyze_module_inner(code, name, typescript)
        })
        .map_err(|diagnostic| map_stack_error(name, diagnostic))?
}

fn analyze_module_inner(
    code: &str,
    name: &str,
    typescript: bool,
) -> Result<StaticAnalysis, ModuleError> {
    let allocator = Allocator::default();
    let parsed = parse(&allocator, code, name, typescript)?;
    let mut top = TopLevel::default();
    top.visit_program(&parsed.program);

    let mut static_imports = Vec::new();
    let mut has_exports = false;
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(declaration) => {
                if declaration.phase.is_some() {
                    return Err(parse_failure(
                        name,
                        code,
                        "This form of `import` is not supported.",
                        declaration.span.start,
                    ));
                }
                if typescript && is_type_only_import(declaration) {
                    continue;
                }
                let specifier = string_literal_value(&declaration.source);
                let kind = validate_import_attributes(
                    name,
                    code,
                    &specifier,
                    declaration.with_clause.as_deref(),
                )?;
                if kind == ImportKind::Json {
                    validate_json_import_specifiers(
                        name,
                        code,
                        &specifier,
                        typescript,
                        declaration.specifiers.as_ref().map(|list| &list[..]),
                    )?;
                }
                static_imports.push(StaticImport { specifier, kind });
            }
            Statement::ExportDeclaration(declaration) => {
                if typescript && is_erased_declaration(&declaration.declaration) {
                    continue;
                }
                if declaration_produces_exports(&declaration.declaration) {
                    has_exports = true;
                }
            }
            Statement::ExportDefaultDeclaration(declaration) => {
                if typescript
                    && matches!(
                        &declaration.declaration,
                        ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
                    )
                {
                    continue;
                }
                has_exports = true;
            }
            Statement::ExportNamedDeclaration(declaration) => {
                if typescript
                    && (declaration.export_kind.is_type()
                        || is_type_only_export_specifiers(&declaration.specifiers))
                {
                    continue;
                }
                if declaration
                    .specifiers
                    .iter()
                    .any(|specifier| !specifier.export_kind.is_type())
                {
                    has_exports = true;
                }
            }
            Statement::ExportFromDeclaration(declaration) => {
                if typescript
                    && (declaration.export_kind.is_type()
                        || is_type_only_export_specifiers(&declaration.specifiers))
                {
                    continue;
                }
                let specifier = string_literal_value(&declaration.source);
                let kind = validate_import_attributes(
                    name,
                    code,
                    &specifier,
                    declaration.with_clause.as_deref(),
                )?;
                if kind == ImportKind::Json {
                    validate_json_export_from_specifiers(
                        name,
                        code,
                        &specifier,
                        typescript,
                        &declaration.specifiers,
                    )?;
                }
                static_imports.push(StaticImport { specifier, kind });
                if declaration
                    .specifiers
                    .iter()
                    .any(|specifier| !specifier.export_kind.is_type())
                {
                    has_exports = true;
                }
            }
            Statement::ExportAllDeclaration(declaration) => {
                if typescript && declaration.export_kind.is_type() {
                    continue;
                }
                let specifier = string_literal_value(&declaration.source);
                let kind = validate_import_attributes(
                    name,
                    code,
                    &specifier,
                    declaration.with_clause.as_deref(),
                )?;
                static_imports.push(StaticImport { specifier, kind });
                has_exports = true;
            }
            _ => {}
        }
    }

    Ok(StaticAnalysis {
        static_imports,
        local_has_tla: top.has_await,
        has_exports,
    })
}

/// Lowers one module or entry to plain JavaScript the module runtime and the compiler accept.
pub(crate) fn lower_module<F>(
    runtime: &Runtime,
    code: &str,
    name: &str,
    typescript: bool,
    kind: LowerKind,
    dep_is_tla: F,
) -> Result<LoweredCode, ModuleError>
where
    F: Fn(&str) -> bool + Send,
{
    runtime
        .with_compile_stack(code, typescript, || {
            lower_module_inner(code, name, typescript, kind, dep_is_tla)
        })
        .map_err(|diagnostic| map_stack_error(name, diagnostic))?
}

fn lower_module_inner<F>(
    code: &str,
    name: &str,
    typescript: bool,
    kind: LowerKind,
    dep_is_tla: F,
) -> Result<LoweredCode, ModuleError>
where
    F: Fn(&str) -> bool,
{
    let allocator = Allocator::default();
    let parsed = parse(&allocator, code, name, typescript)?;
    let mut top = TopLevel::default();
    top.visit_program(&parsed.program);

    if kind == LowerKind::Entry && !entry_has_work(&parsed.program, typescript) {
        return Ok(LoweredCode {
            code: code.to_owned(),
            prologue_lines: 0,
            positions: PositionMap::default(),
            static_imports: Vec::new(),
            local_has_tla: top.has_await,
            has_exports: false,
        });
    }

    let semantic = SemanticBuilder::new().build(&parsed.program);
    let scoping = semantic.semantic.scoping();
    let mut lowerer = Lowerer::new(code, name, typescript, kind, dep_is_tla, scoping);
    lowerer.collect(&parsed.program)?;
    lowerer.rewrite(&parsed.program);
    Ok(lowerer.finish(top.has_return, top.has_await))
}

/// Parses source as a module, turning the first parser error into this crate's diagnostic.
fn parse<'a>(
    allocator: &'a Allocator,
    code: &'a str,
    name: &str,
    typescript: bool,
) -> Result<ParserReturn<'a>, ModuleError> {
    let source_type = if typescript {
        SourceType::ts().with_module(true)
    } else {
        SourceType::mjs()
    };
    let options = ParseOptions {
        allow_return_outside_function: true,
        preserve_parens: true,
        ..ParseOptions::default()
    };
    let parsed = Parser::new(allocator, code, source_type)
        .with_options(options)
        .parse();
    if let Some(error) = parsed.diagnostics.errors().next() {
        let offset = error.labels.first().map_or(0, |label| label.offset());
        return Err(parse_failure(name, code, &error.message, offset));
    }
    if parsed.fatal_error {
        return Err(parse_failure(name, code, "Unexpected token", 0));
    }
    let mut depth = DepthCheck::default();
    depth.visit_program(&parsed.program);
    if let Some(offset) = depth.deepest {
        return Err(parse_failure(
            name,
            code,
            &format!("Program is nested more than {MAX_NESTING} levels deep."),
            offset,
        ));
    }
    Ok(parsed)
}

fn map_stack_error(name: &str, diagnostic: Diagnostic) -> ModuleError {
    match diagnostic.kind {
        DiagnosticKind::ParseError => ModuleError::Parse {
            name: name.to_owned(),
            diagnostic,
        },
        _ => ModuleError::Compile {
            name: name.to_owned(),
            diagnostic,
        },
    }
}

/// Measures AST nesting without recursing past `MAX_NESTING`, guarding semantic analysis and lowering.
#[derive(Default)]
struct DepthCheck {
    depth: u32,
    deepest: Option<u32>,
}

impl DepthCheck {
    fn enter(&mut self, offset: u32) -> bool {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            self.deepest.get_or_insert(offset);
            return false;
        }
        true
    }
}

impl<'a> Visit<'a> for DepthCheck {
    fn visit_expression(&mut self, it: &Expression<'a>) {
        if self.enter(it.span().start) {
            walk::walk_expression(self, it);
        }
        self.depth -= 1;
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        if self.enter(it.span().start) {
            walk::walk_statement(self, it);
        }
        self.depth -= 1;
    }

    fn visit_binding_pattern(&mut self, it: &BindingPattern<'a>) {
        if self.enter(it.span().start) {
            walk::walk_binding_pattern(self, it);
        }
        self.depth -= 1;
    }

    fn visit_assignment_target(&mut self, it: &AssignmentTarget<'a>) {
        if self.enter(it.span().start) {
            walk::walk_assignment_target(self, it);
        }
        self.depth -= 1;
    }

    fn visit_ts_type(&mut self, it: &TSType<'a>) {
        if self.enter(it.span().start) {
            walk::walk_ts_type(self, it);
        }
        self.depth -= 1;
    }

    fn visit_ts_qualified_name(&mut self, it: &TSQualifiedName<'a>) {
        if self.enter(it.span().start) {
            walk::walk_ts_qualified_name(self, it);
        }
        self.depth -= 1;
    }

    fn visit_ts_namespace_declaration(&mut self, it: &TSNamespaceDeclaration<'a>) {
        if self.enter(it.span().start) {
            walk::walk_ts_namespace_declaration(self, it);
        }
        self.depth -= 1;
    }
}

/// The error a parse failure becomes, located at the first byte of what oxc names.
fn parse_failure(name: &str, code: &str, reason: &str, offset: u32) -> ModuleError {
    let (line, column) = line_column(code, offset);
    ModuleError::Parse {
        name: name.to_owned(),
        diagnostic: Diagnostic {
            kind: DiagnosticKind::ParseError,
            message: format!("SyntaxError: {reason}\n    at {name}:{line}:{column}").into(),
            location: Some((line, column)),
            suggestions: Vec::new(),
        },
    }
}

/// The 1-based line and UTF-16 column of a byte offset.
pub(crate) fn line_column(code: &str, offset: u32) -> (u32, u32) {
    let at = boundary(code, offset as usize);
    let before = &code[..at];
    let line = before.bytes().filter(|byte| *byte == b'\n').count() as u32 + 1;
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let column = code[line_start..at].encode_utf16().count() as u32 + 1;
    (line, column)
}

/// An offset clamped into the code and moved back to a character boundary.
fn boundary(code: &str, at: usize) -> usize {
    let mut at = at.min(code.len());
    while at > 0 && !code.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Finds top-level await and return without descending into functions or class bodies.
#[derive(Default)]
struct TopLevel {
    has_await: bool,
    has_return: bool,
}

impl<'a> Visit<'a> for TopLevel {
    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(&mut self, _arrow: &ArrowFunctionExpression<'a>) {}

    fn visit_static_block(&mut self, _block: &StaticBlock<'a>) {}

    fn visit_class(&mut self, class: &Class<'a>) {
        if let Some(heritage) = &class.heritage {
            self.visit_expression(&heritage.expression);
        }
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(method) if method.computed => {
                    self.visit_property_key(&method.key);
                }
                ClassElement::PropertyDefinition(property) if property.computed => {
                    self.visit_property_key(&property.key);
                }
                ClassElement::AccessorProperty(accessor) if accessor.computed => {
                    self.visit_property_key(&accessor.key);
                }
                _ => {}
            }
        }
    }

    fn visit_await_expression(&mut self, expression: &AwaitExpression<'a>) {
        self.has_await = true;
        walk::walk_await_expression(self, expression);
    }

    fn visit_for_of_statement(&mut self, statement: &ForOfStatement<'a>) {
        if statement.r#await {
            self.has_await = true;
        }
        walk::walk_for_of_statement(self, statement);
    }

    fn visit_return_statement(&mut self, statement: &ReturnStatement<'a>) {
        self.has_return = true;
        walk::walk_return_statement(self, statement);
    }
}

/// Whether an entry has any module syntax or dynamic import that lowering must handle.
fn entry_has_work(program: &Program<'_>, _typescript: bool) -> bool {
    for statement in &program.body {
        if matches!(
            statement,
            Statement::ImportDeclaration(_)
                | Statement::ExportDeclaration(_)
                | Statement::ExportDefaultDeclaration(_)
                | Statement::ExportNamedDeclaration(_)
                | Statement::ExportFromDeclaration(_)
                | Statement::ExportAllDeclaration(_)
        ) {
            return true;
        }
    }
    let mut dynamic = DynamicImports::default();
    dynamic.visit_program(program);
    dynamic.found
}

/// Whether a program calls import() anywhere.
#[derive(Default)]
struct DynamicImports {
    found: bool,
}

impl<'a> Visit<'a> for DynamicImports {
    fn visit_import_expression(&mut self, _expression: &ImportExpression<'a>) {
        self.found = true;
    }
}

/// import type declarations, and imports whose specifiers are all type-only: erased with no runtime request.
fn is_type_only_import(declaration: &ImportDeclaration<'_>) -> bool {
    declaration.import_kind.is_type()
        || declaration.specifiers.as_ref().is_some_and(|specifiers| {
            !specifiers.is_empty()
                && specifiers.iter().all(|specifier| {
                    matches!(
                        specifier,
                        ImportDeclarationSpecifier::ImportSpecifier(import)
                            if import.import_kind.is_type()
                    )
                })
        })
}

/// An export whose specifiers are all type-only.
fn is_type_only_export_specifiers(specifiers: &[ExportSpecifier<'_>]) -> bool {
    !specifiers.is_empty()
        && specifiers
            .iter()
            .all(|specifier| specifier.export_kind.is_type())
}

/// A declaration TypeScript erases entirely, in a TypeScript module.
fn is_erased_declaration(declaration: &Declaration<'_>) -> bool {
    match declaration {
        Declaration::TSTypeAliasDeclaration(_)
        | Declaration::TSInterfaceDeclaration(_)
        | Declaration::TSGlobalDeclaration(_) => true,
        Declaration::TSExternalModuleDeclaration(module) => module.declare,
        Declaration::TSNamespaceDeclaration(module) => module.declare,
        Declaration::TSEnumDeclaration(enumeration) => enumeration.declare,
        Declaration::VariableDeclaration(variables) => variables.declare,
        Declaration::FunctionDeclaration(function) => function.declare || function.body.is_none(),
        Declaration::ClassDeclaration(class) => class.declare,
        Declaration::TSImportEqualsDeclaration(_) => false,
    }
}

/// Every name a binding pattern binds, recursively.
fn binding_names(pattern: &BindingPattern<'_>, names: &mut Vec<String>) {
    match pattern {
        BindingPattern::BindingIdentifier(identifier) => {
            names.push(identifier.name.as_str().to_owned());
        }
        BindingPattern::ObjectPattern(object) => {
            for property in &object.properties {
                binding_names(&property.value, names);
            }
            if let Some(rest) = &object.rest {
                binding_names(&rest.argument, names);
            }
        }
        BindingPattern::ArrayPattern(array) => {
            for element in array.elements.iter().flatten() {
                binding_names(element, names);
            }
            if let Some(rest) = &array.rest {
                binding_names(&rest.argument, names);
            }
        }
        BindingPattern::AssignmentPattern(assignment) => {
            binding_names(&assignment.left, names);
        }
    }
}

/// Whether a declaration in export <declaration> binds a value that is exported.
fn declaration_produces_exports(declaration: &Declaration<'_>) -> bool {
    matches!(
        declaration,
        Declaration::VariableDeclaration(_)
            | Declaration::FunctionDeclaration(_)
            | Declaration::ClassDeclaration(_)
    )
}

/// The text of a string literal, with U+FFFD for a lone surrogate.
fn string_literal_value(literal: &StringLiteral<'_>) -> String {
    match literal.value.as_str() {
        Some(text) => text.to_owned(),
        None => String::from_utf16_lossy(&literal.value.encode_utf16().collect::<Vec<_>>()),
    }
}

/// The name an export or import specifier names.
fn module_export_name(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(identifier) => identifier.name.as_str().to_owned(),
        ModuleExportName::IdentifierReference(reference) => reference.name.as_str().to_owned(),
        ModuleExportName::StringLiteral(literal) => string_literal_value(literal),
    }
}

/// The key of one import attribute, as written in the source.
fn import_attribute_key(key: &ImportAttributeKey<'_>) -> String {
    match key {
        ImportAttributeKey::Identifier(identifier) => identifier.name.as_str().to_owned(),
        ImportAttributeKey::StringLiteral(literal) => string_literal_value(literal),
    }
}

/// What a `with` clause asks a specifier to be imported as, rejecting everything but `type: "json"`.
fn validate_import_attributes(
    name: &str,
    code: &str,
    specifier: &str,
    with_clause: Option<&WithClause<'_>>,
) -> Result<ImportKind, ModuleError> {
    let Some(clause) = with_clause else {
        return Ok(ImportKind::Js);
    };
    if clause.keyword == WithClauseKeyword::Assert {
        return Err(parse_failure(
            name,
            code,
            "Import assertions (`assert`) are not supported; use `with` for import attributes.",
            clause.span.start,
        ));
    }
    let mut seen = HashSet::new();
    let mut kind = ImportKind::Js;
    for attr in &clause.with_entries {
        let key = import_attribute_key(&attr.key);
        if !seen.insert(key.clone()) {
            return Err(parse_failure(
                name,
                code,
                &format!("Duplicate import attribute '{key}' on '{specifier}'."),
                attr.key.span().start,
            ));
        }
        let value = string_literal_value(&attr.value);
        if key != "type" {
            return Err(parse_failure(
                name,
                code,
                &format!("Unsupported import attribute '{key}' on '{specifier}'."),
                attr.span.start,
            ));
        }
        if value != "json" {
            return Err(parse_failure(
                name,
                code,
                &format!("Unsupported import attribute 'type: {value}' on '{specifier}'."),
                attr.span.start,
            ));
        }
        kind = ImportKind::Json;
    }
    Ok(kind)
}

/// Rejects a JSON module import that names anything but its `default` export.
fn validate_json_import_specifiers(
    name: &str,
    code: &str,
    specifier: &str,
    typescript: bool,
    specifiers: Option<&[ImportDeclarationSpecifier<'_>]>,
) -> Result<(), ModuleError> {
    for spec in specifiers.unwrap_or(&[]) {
        let ImportDeclarationSpecifier::ImportSpecifier(import) = spec else {
            continue;
        };
        if typescript && import.import_kind.is_type() {
            continue;
        }
        let imported = module_export_name(&import.imported);
        if imported != "default" {
            return Err(parse_failure(
                name,
                code,
                &format!(
                    "JSON module '{specifier}' does not provide an export named '{imported}'."
                ),
                import.span.start,
            ));
        }
    }
    Ok(())
}

/// Rejects a JSON module re-export from that names anything but its `default` export.
fn validate_json_export_from_specifiers(
    name: &str,
    code: &str,
    specifier: &str,
    typescript: bool,
    specifiers: &[ExportSpecifier<'_>],
) -> Result<(), ModuleError> {
    for entry in specifiers {
        if typescript && entry.export_kind.is_type() {
            continue;
        }
        let imported = module_export_name(&entry.local);
        if imported != "default" {
            return Err(parse_failure(
                name,
                code,
                &format!(
                    "JSON module '{specifier}' does not provide an export named '{imported}'."
                ),
                entry.span.start,
            ));
        }
    }
    Ok(())
}

/// Whether a name can follow a dot in JavaScript source.
fn is_ascii_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' || first == '$' => {}
        _ => return false,
    }
    characters
        .all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '$')
}

/// A property read of a module's namespace.
fn property_access(module_var: &str, export_name: &str) -> String {
    if is_ascii_identifier(export_name) {
        format!("{module_var}.{export_name}")
    } else {
        format!("{module_var}[{}]", quote(export_name))
    }
}

/// A JavaScript string literal.
fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned())
}

/// A collision-free prefix for every binding lowering introduces, computed in a single O(N) pass.
fn pick_prefix(code: &str) -> String {
    let bytes = code.as_bytes();
    let mut bare_used = false;
    let mut used_indices = HashSet::new();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if &bytes[i..i + 4] == b"__ps" {
            let mut j = i + 4;
            if bytes[j] == b'_' {
                bare_used = true;
                i = j + 1;
                continue;
            }
            let digit_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > digit_start
                && j < bytes.len()
                && bytes[j] == b'_'
                && let Ok(text) = std::str::from_utf8(&bytes[digit_start..j])
                && let Ok(index) = text.parse::<u32>()
            {
                used_indices.insert(index);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    if !bare_used {
        return "__ps_".to_owned();
    }
    let mut index = 1u32;
    while used_indices.contains(&index) {
        index = index.saturating_add(1);
    }
    format!("__ps{index}_")
}

/// Unwraps parentheses and erasable TypeScript expression wrappers to find a direct identifier callee/tag.
fn unwrap_callee_ident<'a>(mut expr: &'a Expression<'a>) -> Option<&'a IdentifierReference<'a>> {
    loop {
        match expr {
            Expression::Identifier(reference) => return Some(reference),
            Expression::ParenthesizedExpression(parens) => expr = &parens.expression,
            Expression::TSAsExpression(ts) => expr = &ts.expression,
            Expression::TSSatisfiesExpression(ts) => expr = &ts.expression,
            Expression::TSNonNullExpression(ts) => expr = &ts.expression,
            Expression::TSInstantiationExpression(ts) => expr = &ts.expression,
            _ => return None,
        }
    }
}

/// Finds the first '(' outside line and block comments.
fn find_open_paren(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => return Some(i),
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            _ => i += 1,
        }
    }
    None
}

/// How many newlines a span of source holds.
fn newline_count(text: &str) -> usize {
    text.bytes().filter(|byte| *byte == b'\n').count()
}

/// One textual edit of the source.
struct Edit {
    start: u32,
    end: u32,
    text: String,
}

/// An applied edit: the byte range of its text in the output, and of the source text it replaced.
type Applied = (Range<u32>, Range<u32>);

/// `code` with `edits` applied (one that overlaps an edit already applied is left out), and the edits applied, in
/// source order.
fn apply_edits(code: &str, mut edits: Vec<Edit>) -> (String, Vec<Applied>) {
    edits.sort_by_key(|edit| (std::cmp::Reverse(edit.start), std::cmp::Reverse(edit.end)));
    let mut kept = Vec::with_capacity(edits.len());
    let mut floor = usize::MAX;
    for edit in edits {
        let start = boundary(code, edit.start as usize);
        let end = boundary(code, edit.end as usize).max(start);
        // A span that starts before an edit already kept would be overwritten twice: leave it alone.
        if end > floor {
            continue;
        }
        kept.push((start, end, edit.text));
        floor = start;
    }
    let mut output =
        String::with_capacity(code.len() + kept.iter().map(|k| k.2.len()).sum::<usize>());
    let mut replaced = Vec::with_capacity(kept.len());
    let mut at = 0;
    for (start, end, text) in kept.into_iter().rev() {
        output.push_str(&code[at..start]);
        let from = output.len() as u32;
        output.push_str(&text);
        replaced.push((from..output.len() as u32, start as u32..end as u32));
        at = end;
    }
    output.push_str(&code[at..]);
    (output, replaced)
}

/// Where an imported binding lives.
#[derive(Debug, Clone)]
enum ImportBinding {
    Property {
        module_var: String,
        export_name: String,
    },
    Namespace {
        module_var: String,
    },
}

impl ImportBinding {
    fn access(&self) -> String {
        match self {
            ImportBinding::Property {
                module_var,
                export_name,
            } => property_access(module_var, export_name),
            ImportBinding::Namespace { module_var } => module_var.clone(),
        }
    }
}

/// Collects the edits, getters and loads that lower one module.
struct Lowerer<'s, F> {
    code: &'s str,
    name: &'s str,
    typescript: bool,
    kind: LowerKind,
    dep_is_tla: F,
    prefix: String,
    exports: String,
    runtime: String,
    id: String,
    default: String,
    next: usize,
    static_imports: Vec<String>,
    /// Each with the source offset of the declaration it comes from, where the prologue reports it.
    getters: Vec<(String, u32)>,
    loads: Vec<(String, u32)>,
    star_reexports: Vec<(String, u32)>,
    edits: Vec<Edit>,
    default_declaration: bool,
    has_exports: bool,
    import_bindings: HashMap<SymbolId, ImportBinding>,
    scoping: &'s Scoping,
}

impl<'s, F: Fn(&str) -> bool> Lowerer<'s, F> {
    fn new(
        code: &'s str,
        name: &'s str,
        typescript: bool,
        kind: LowerKind,
        dep_is_tla: F,
        scoping: &'s Scoping,
    ) -> Self {
        let prefix = pick_prefix(code);
        let runtime = match kind {
            LowerKind::Entry => "__ps_mod".to_owned(),
            LowerKind::Module { .. } => format!("{prefix}m"),
        };
        Self {
            code,
            name,
            typescript,
            kind,
            dep_is_tla,
            exports: format!("{prefix}e"),
            runtime,
            id: format!("{prefix}id"),
            default: format!("{prefix}d"),
            prefix,
            next: 0,
            static_imports: Vec::new(),
            getters: Vec::new(),
            loads: Vec::new(),
            star_reexports: Vec::new(),
            edits: Vec::new(),
            default_declaration: false,
            has_exports: false,
            import_bindings: HashMap::new(),
            scoping,
        }
    }

    fn slice(&self, start: u32, end: u32) -> &str {
        let start = boundary(self.code, start as usize);
        let end = boundary(self.code, end as usize).max(start);
        &self.code[start..end]
    }

    fn next_module_var(&mut self) -> String {
        let module_var = format!("{}{}", self.prefix, self.next);
        self.next += 1;
        module_var
    }

    /// Erases a span, keeping only the newlines it held.
    fn erase(&mut self, span: Span) {
        let newlines = newline_count(self.slice(span.start, span.end));
        self.edits.push(Edit {
            start: span.start,
            end: span.end,
            text: "\n".repeat(newlines),
        });
    }

    /// Blanks a span, keeping its newlines and the UTF-16 columns after it.
    fn blank(&mut self, start: u32, end: u32) {
        let mut text = String::new();
        for character in self.slice(start, end).chars() {
            if character == '\n' {
                text.push('\n');
            } else {
                text.extend(std::iter::repeat_n(' ', character.len_utf16()));
            }
        }
        self.edits.push(Edit { start, end, text });
    }

    fn getter(&mut self, name: &str, value: &str, at: u32) {
        let target = self.exports.clone();
        self.getters.push((
            format!(
                "Object.defineProperty({target},{},{{enumerable:true,get(){{return {value};}}}});",
                quote(name)
            ),
            at,
        ));
        self.has_exports = true;
    }

    /// `runtime.reexportAll(exports, [...])` for the `export *` declarations, reported at the first.
    fn reexport_all(&self, code: &mut String, added: &mut impl FnMut(&mut String, &str, u32)) {
        let Some((_, at)) = self.star_reexports.first() else {
            return;
        };
        let modules: Vec<&str> = self
            .star_reexports
            .iter()
            .map(|(m, _)| m.as_str())
            .collect();
        let call = format!(
            "{}.reexportAll({},[{}]);",
            self.runtime,
            self.exports,
            modules.join(",")
        );
        added(code, &call, *at);
    }

    fn load_statement(
        &self,
        module_var: Option<&str>,
        specifier: &str,
        kind: ImportKind,
    ) -> String {
        let literal = quote(specifier);
        let call = if kind == ImportKind::Json {
            format!("{}.sync({},{},\"json\")", self.runtime, self.id, literal)
        } else if (self.dep_is_tla)(specifier) {
            format!("await {}.async({},{})", self.runtime, self.id, literal)
        } else {
            format!("{}.sync({},{})", self.runtime, self.id, literal)
        };
        match module_var {
            Some(module_var) => format!("const {module_var}={call};"),
            None => format!("{call};"),
        }
    }

    fn bind_import(&mut self, local: &BindingIdentifier<'_>, binding: ImportBinding) {
        let symbol = local.symbol_id.get().or_else(|| {
            self.scoping
                .find_binding(self.scoping.root_scope_id(), local.name)
        });
        if let Some(symbol) = symbol {
            self.import_bindings.insert(symbol, binding);
        }
    }

    /// The import binding an identifier resolves to, if it resolves to one.
    fn binding_of(&self, reference: &IdentifierReference<'_>) -> Option<&ImportBinding> {
        let reference_id = reference.reference_id.get()?;
        let resolved = self.scoping.get_reference(reference_id);
        self.import_bindings.get(&resolved.symbol_id()?)
    }

    fn collect<'a>(&mut self, program: &Program<'a>) -> Result<(), ModuleError> {
        if let Some(hashbang) = &program.hashbang {
            self.erase(hashbang.span);
        }
        for statement in &program.body {
            match statement {
                Statement::ImportDeclaration(declaration) => self.collect_import(declaration)?,
                Statement::ExportDeclaration(declaration) => {
                    self.collect_export_declaration(declaration);
                }
                Statement::ExportDefaultDeclaration(declaration) => {
                    self.collect_export_default(declaration);
                }
                Statement::ExportNamedDeclaration(declaration) => {
                    self.collect_export_named(declaration)?;
                }
                Statement::ExportFromDeclaration(declaration) => {
                    self.collect_export_from(declaration)?;
                }
                Statement::ExportAllDeclaration(declaration) => {
                    self.collect_export_all(declaration)?;
                }
                other => self.collect_erased(other),
            }
        }
        Ok(())
    }

    fn collect_import(&mut self, declaration: &ImportDeclaration<'_>) -> Result<(), ModuleError> {
        if declaration.phase.is_some() {
            return Err(parse_failure(
                self.name,
                self.code,
                "This form of `import` is not supported.",
                declaration.span.start,
            ));
        }
        if self.typescript && is_type_only_import(declaration) {
            self.blank(declaration.span.start, declaration.span.end);
            return Ok(());
        }
        let specifier = string_literal_value(&declaration.source);
        let kind = validate_import_attributes(
            self.name,
            self.code,
            &specifier,
            declaration.with_clause.as_deref(),
        )?;
        if kind == ImportKind::Json {
            validate_json_import_specifiers(
                self.name,
                self.code,
                &specifier,
                self.typescript,
                declaration.specifiers.as_ref().map(|list| &list[..]),
            )?;
        }
        let has_value_bindings = declaration.specifiers.as_ref().is_some_and(|specifiers| {
            specifiers.iter().any(|s| match s {
                ImportDeclarationSpecifier::ImportSpecifier(import) => {
                    !import.import_kind.is_type()
                }
                _ => true,
            })
        });
        let module_var = has_value_bindings.then(|| self.next_module_var());
        let load = self.load_statement(module_var.as_deref(), &specifier, kind);
        self.static_imports.push(specifier);
        self.loads.push((load, declaration.span.start));
        if let (Some(module_var), Some(specifiers)) = (module_var, &declaration.specifiers) {
            for specifier in specifiers {
                match specifier {
                    ImportDeclarationSpecifier::ImportSpecifier(import) => {
                        if import.import_kind.is_type() {
                            continue;
                        }
                        self.bind_import(
                            &import.local,
                            ImportBinding::Property {
                                module_var: module_var.clone(),
                                export_name: module_export_name(&import.imported),
                            },
                        );
                    }
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(default) => {
                        self.bind_import(
                            &default.local,
                            ImportBinding::Property {
                                module_var: module_var.clone(),
                                export_name: "default".to_owned(),
                            },
                        );
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(namespace) => {
                        self.bind_import(
                            &namespace.local,
                            ImportBinding::Namespace {
                                module_var: module_var.clone(),
                            },
                        );
                    }
                }
            }
        }
        self.blank(declaration.span.start, declaration.span.end);
        Ok(())
    }

    fn collect_export_declaration(&mut self, declaration: &ExportDeclaration<'_>) {
        if self.typescript && is_erased_declaration(&declaration.declaration) {
            self.blank(declaration.span.start, declaration.span.end);
            return;
        }
        self.blank(declaration.span.start, declaration.declaration.span().start);
        match &declaration.declaration {
            Declaration::VariableDeclaration(variables) => {
                let mut names = Vec::new();
                for declarator in &variables.declarations {
                    binding_names(&declarator.id, &mut names);
                }
                for name in names {
                    self.getter(&name, &name, declaration.span.start);
                }
            }
            Declaration::FunctionDeclaration(function) => {
                if let Some(id) = &function.id {
                    let name = id.name.as_str().to_owned();
                    self.getter(&name, &name, declaration.span.start);
                }
            }
            Declaration::ClassDeclaration(class) => {
                if let Some(id) = &class.id {
                    let name = id.name.as_str().to_owned();
                    self.getter(&name, &name, declaration.span.start);
                }
            }
            _ => {}
        }
    }

    fn collect_export_default(&mut self, declaration: &ExportDefaultDeclaration<'_>) {
        match &declaration.declaration {
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => {
                if self.typescript {
                    self.erase(declaration.span);
                }
            }
            ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                if self.typescript && (function.declare || function.body.is_none()) {
                    self.erase(declaration.span);
                    return;
                }
                match &function.id {
                    Some(id) => {
                        let name = id.name.as_str().to_owned();
                        self.blank(declaration.span.start, function.span.start);
                        self.getter("default", &name, declaration.span.start);
                    }
                    None => {
                        self.lower_default_expression(declaration.span.start, function.span.start);
                        self.edits.push(Edit {
                            start: declaration.span.end,
                            end: declaration.span.end,
                            text: ";".to_owned(),
                        });
                    }
                }
            }
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                if self.typescript && class.declare {
                    self.erase(declaration.span);
                    return;
                }
                match &class.id {
                    Some(id) => {
                        let name = id.name.as_str().to_owned();
                        self.blank(declaration.span.start, class.span.start);
                        self.getter("default", &name, declaration.span.start);
                    }
                    None => {
                        self.lower_default_expression(declaration.span.start, class.span.start);
                        self.edits.push(Edit {
                            start: declaration.span.end,
                            end: declaration.span.end,
                            text: ";".to_owned(),
                        });
                    }
                }
            }
            other => {
                if let Some(expression) = other.as_expression() {
                    self.lower_default_expression(declaration.span.start, expression.span().start);
                }
            }
        }
    }

    /// export default <expression> becomes __ps_d=<expression> behind a getter, the prefix padded so the
    /// expression keeps its original column.
    fn lower_default_expression(&mut self, start: u32, expression_start: u32) {
        let default = self.default.clone();
        self.default_declaration = true;
        self.getter("default", &default, start);
        let prefix = format!("{default}=");
        let prefix_width = prefix.encode_utf16().count();
        let replaced = self.slice(start, expression_start);
        let newlines = newline_count(replaced);
        let text = if newlines == 0 {
            let width = replaced.encode_utf16().count();
            format!("{prefix}{}", " ".repeat(width.saturating_sub(prefix_width)))
        } else {
            // Keep the span's newlines and pad the line the expression starts on to its column.
            let last_line_start = replaced.rfind('\n').map_or(0, |index| index + 1);
            let width = replaced[last_line_start..].encode_utf16().count();
            format!("{prefix}{}{}", "\n".repeat(newlines), " ".repeat(width))
        };
        self.edits.push(Edit {
            start,
            end: expression_start,
            text,
        });
    }

    fn collect_export_named(
        &mut self,
        declaration: &ExportNamedDeclaration<'_>,
    ) -> Result<(), ModuleError> {
        if self.typescript
            && (declaration.export_kind.is_type()
                || is_type_only_export_specifiers(&declaration.specifiers))
        {
            self.blank(declaration.span.start, declaration.span.end);
            return Ok(());
        }
        self.blank(declaration.span.start, declaration.span.end);
        for specifier in &declaration.specifiers {
            if specifier.export_kind.is_type() {
                continue;
            }
            let exported = module_export_name(&specifier.exported);
            let value = self.local_export_expression(&specifier.local)?;
            self.getter(&exported, &value, declaration.span.start);
        }
        Ok(())
    }

    fn local_export_expression(&self, local: &ModuleExportName<'_>) -> Result<String, ModuleError> {
        match local {
            ModuleExportName::IdentifierReference(reference) => {
                if let Some(import) = self.binding_of(reference) {
                    return Ok(import.access());
                }
                let is_bound = reference
                    .reference_id
                    .get()
                    .and_then(|id| self.scoping.get_reference(id).symbol_id())
                    .is_some()
                    || self
                        .scoping
                        .find_binding(self.scoping.root_scope_id(), reference.name)
                        .is_some();
                if !is_bound {
                    return Err(parse_failure(
                        self.name,
                        self.code,
                        &format!("Export '{}' is not defined.", reference.name),
                        reference.span.start,
                    ));
                }
                Ok(reference.name.as_str().to_owned())
            }
            other => Ok(module_export_name(other)),
        }
    }

    fn collect_export_from(
        &mut self,
        declaration: &ExportFromDeclaration<'_>,
    ) -> Result<(), ModuleError> {
        if self.typescript
            && (declaration.export_kind.is_type()
                || is_type_only_export_specifiers(&declaration.specifiers))
        {
            self.blank(declaration.span.start, declaration.span.end);
            return Ok(());
        }
        self.blank(declaration.span.start, declaration.span.end);
        let specifier = string_literal_value(&declaration.source);
        let kind = validate_import_attributes(
            self.name,
            self.code,
            &specifier,
            declaration.with_clause.as_deref(),
        )?;
        if kind == ImportKind::Json {
            validate_json_export_from_specifiers(
                self.name,
                self.code,
                &specifier,
                self.typescript,
                &declaration.specifiers,
            )?;
        }
        let module_var = self.next_module_var();
        let load = self.load_statement(Some(&module_var), &specifier, kind);
        self.static_imports.push(specifier);
        self.loads.push((load, declaration.span.start));
        for entry in &declaration.specifiers {
            if entry.export_kind.is_type() {
                continue;
            }
            let exported = module_export_name(&entry.exported);
            let imported = module_export_name(&entry.local);
            let value = property_access(&module_var, &imported);
            self.getter(&exported, &value, declaration.span.start);
        }
        Ok(())
    }

    fn collect_export_all(
        &mut self,
        declaration: &ExportAllDeclaration<'_>,
    ) -> Result<(), ModuleError> {
        if self.typescript && declaration.export_kind.is_type() {
            self.blank(declaration.span.start, declaration.span.end);
            return Ok(());
        }
        self.blank(declaration.span.start, declaration.span.end);
        let specifier = string_literal_value(&declaration.source);
        let kind = validate_import_attributes(
            self.name,
            self.code,
            &specifier,
            declaration.with_clause.as_deref(),
        )?;
        let module_var = self.next_module_var();
        let load = self.load_statement(Some(&module_var), &specifier, kind);
        self.static_imports.push(specifier);
        match &declaration.exported {
            Some(exported) => {
                let name = module_export_name(exported);
                self.loads.push((load, declaration.span.start));
                self.getter(&name, &module_var, declaration.span.start);
            }
            None => {
                self.loads.push((load, declaration.span.start));
                self.star_reexports
                    .push((module_var, declaration.span.start));
                self.has_exports = true;
            }
        }
        Ok(())
    }

    fn collect_erased(&mut self, statement: &Statement<'_>) {
        if !self.typescript {
            return;
        }
        if matches!(statement, Statement::TSNamespaceExportDeclaration(_)) {
            self.blank(statement.span().start, statement.span().end);
            return;
        }
        if let Some(declaration) = statement.as_declaration()
            && is_erased_declaration(declaration)
        {
            self.blank(statement.span().start, statement.span().end);
        }
    }

    /// Rewrites every value reference to an imported binding, and every dynamic import.
    fn rewrite<'a>(&mut self, program: &Program<'a>) {
        let mut visitor = Rewrite {
            code: self.code,
            scoping: self.scoping,
            bindings: &self.import_bindings,
            runtime: &self.runtime,
            id: &self.id,
            edits: &mut self.edits,
            consumed: HashSet::new(),
            statement_starts: HashSet::new(),
        };
        visitor.visit_program(program);
    }

    fn finish(mut self, has_return: bool, local_has_tla: bool) -> LoweredCode {
        let (body, replaced) = apply_edits(self.code, std::mem::take(&mut self.edits));
        let mut code = String::new();
        let body_at;
        // Prologue code, with the source offset of the declaration it comes from.
        let mut anchors: Vec<(Range<u32>, u32)> = Vec::new();
        let mut added = |code: &mut String, text: &str, at: u32| {
            let start = code.len() as u32;
            code.push_str(text);
            anchors.push((start..code.len() as u32, at));
        };
        match self.kind {
            LowerKind::Module { has_tla } => {
                code.push_str("return (");
                if has_tla {
                    code.push_str("async ");
                }
                code.push_str("function(");
                code.push_str(&self.exports);
                code.push(',');
                code.push_str(&self.runtime);
                code.push(',');
                code.push_str(&self.id);
                code.push_str("){\"use strict\";");
                if self.default_declaration {
                    code.push_str("let ");
                    code.push_str(&self.default);
                    code.push(';');
                }
                for (getter, at) in &self.getters {
                    added(&mut code, getter, *at);
                }
                for (load, at) in &self.loads {
                    added(&mut code, load, *at);
                }
                self.reexport_all(&mut code, &mut added);
                code.push('\n');
                body_at = code.len() as u32;
                code.push_str(&body);
                code.push_str("\n});");
            }
            LowerKind::Entry => {
                // Entry modules run in strict mode (ESM read-only bindings throw TypeError on write)
                // and pass "" as referrer so ModuleLoader::load receives None for entry imports.
                code.push_str("\"use strict\";const ");
                code.push_str(&self.id);
                code.push_str("=\"\";");
                if self.default_declaration {
                    code.push_str("let ");
                    code.push_str(&self.default);
                    code.push(';');
                }
                if self.has_exports {
                    code.push_str("const ");
                    code.push_str(&self.exports);
                    code.push_str("=Object.create(null);");
                    for (getter, at) in &self.getters {
                        added(&mut code, getter, *at);
                    }
                }
                for (load, at) in &self.loads {
                    added(&mut code, load, *at);
                }
                self.reexport_all(&mut code, &mut added);
                code.push('\n');
                body_at = code.len() as u32;
                code.push_str(&body);
                if self.has_exports && !has_return {
                    code.push_str("\nreturn ");
                    code.push_str(&self.exports);
                    code.push(';');
                }
            }
        }
        // A source offset's place in `code`: past the edits before it, at the start of one it falls in.
        let lowered = |at: u32| {
            let before = replaced.partition_point(|(_, source)| source.end <= at);
            let place = match replaced.get(before) {
                Some((output, source)) if source.start <= at => output.start,
                _ => match before.checked_sub(1).map(|i| &replaced[i]) {
                    Some((output, source)) => output.end + (at - source.end),
                    None => at,
                },
            };
            place + body_at
        };
        let anchors: Vec<(Range<u32>, u32)> = anchors
            .into_iter()
            .map(|(range, at)| (range, lowered(at)))
            .collect();
        let positions = PositionMap::new(
            &code,
            replaced.iter().map(|(output, source)| {
                (
                    output.start + body_at..output.end + body_at,
                    &self.code[source.start as usize..source.end as usize],
                )
            }),
            anchors,
        );
        LoweredCode {
            code,
            prologue_lines: 1,
            positions,
            static_imports: self.static_imports,
            local_has_tla,
            has_exports: self.has_exports,
        }
    }
}

/// Rewrites value references to imported bindings into reads of their module namespace.
struct Rewrite<'s> {
    code: &'s str,
    scoping: &'s Scoping,
    bindings: &'s HashMap<SymbolId, ImportBinding>,
    runtime: &'s str,
    id: &'s str,
    edits: &'s mut Vec<Edit>,
    consumed: HashSet<u32>,
    /// Where expression statements start: a call target rewritten there must not start with `(`.
    statement_starts: HashSet<u32>,
}

impl Rewrite<'_> {
    fn bound(&self, reference: &IdentifierReference<'_>) -> Option<&ImportBinding> {
        let reference_id = reference.reference_id.get()?;
        let resolved = self.scoping.get_reference(reference_id);
        if !resolved.flags().is_value() {
            return None;
        }
        self.bindings.get(&resolved.symbol_id()?)
    }

    fn access(&self, reference: &IdentifierReference<'_>) -> Option<String> {
        self.bound(reference).map(ImportBinding::access)
    }

    /// What a direct call or tag becomes: `(0, ns.x)` keeps its this undefined, a namespace stays itself. At the start
    /// of an expression statement it is `void 0,(0, ns.x)`: a statement starting with `(` would go on from a previous
    /// line that has no semicolon (`a()\n(0, ns.b)()` is one call), where the identifier it replaces ends that line
    /// by automatic semicolon insertion. The comma keeps the statement's value, also as the body of an `if`.
    fn call_target(&self, reference: &IdentifierReference<'_>) -> Option<String> {
        let binding = self.bound(reference)?;
        Some(match binding {
            ImportBinding::Property { .. }
                if self.statement_starts.contains(&reference.span.start) =>
            {
                format!("void 0,(0,{})", binding.access())
            }
            ImportBinding::Property { .. } => format!("(0,{})", binding.access()),
            ImportBinding::Namespace { module_var } => module_var.clone(),
        })
    }

    fn replace(&mut self, start: u32, end: u32, text: String) {
        self.edits.push(Edit { start, end, text });
    }
}

impl<'a> Visit<'a> for Rewrite<'_> {
    fn visit_import_declaration(&mut self, _declaration: &ImportDeclaration<'a>) {}

    fn visit_export_named_declaration(&mut self, _declaration: &ExportNamedDeclaration<'a>) {}

    fn visit_export_from_declaration(&mut self, _declaration: &ExportFromDeclaration<'a>) {}

    fn visit_export_all_declaration(&mut self, _declaration: &ExportAllDeclaration<'a>) {}

    fn visit_ts_type(&mut self, _ty: &TSType<'a>) {}

    fn visit_ts_enum_declaration(&mut self, _declaration: &TSEnumDeclaration<'a>) {}

    fn visit_ts_namespace_declaration(&mut self, _declaration: &TSNamespaceDeclaration<'a>) {}

    fn visit_ts_external_module_declaration(
        &mut self,
        _declaration: &TSExternalModuleDeclaration<'a>,
    ) {
    }

    fn visit_ts_global_declaration(&mut self, _declaration: &TSGlobalDeclaration<'a>) {}

    fn visit_ts_import_equals_declaration(&mut self, _declaration: &TSImportEqualsDeclaration<'a>) {
    }

    fn visit_ts_interface_declaration(&mut self, _declaration: &TSInterfaceDeclaration<'a>) {}

    fn visit_ts_type_alias_declaration(&mut self, _declaration: &TSTypeAliasDeclaration<'a>) {}

    fn visit_ts_export_assignment(&mut self, _assignment: &TSExportAssignment<'a>) {}

    fn visit_ts_namespace_export_declaration(
        &mut self,
        _declaration: &TSNamespaceExportDeclaration<'a>,
    ) {
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        if declaration.declare {
            return;
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if function.declare || function.body.is_none() {
            return;
        }
        walk::walk_function(self, function, flags);
    }

    fn visit_class(&mut self, class: &Class<'a>) {
        if class.declare {
            return;
        }
        walk::walk_class(self, class);
    }

    fn visit_identifier_reference(&mut self, reference: &IdentifierReference<'a>) {
        if self.consumed.contains(&reference.span.start) {
            return;
        }
        if let Some(access) = self.access(reference) {
            self.replace(reference.span.start, reference.span.end, access);
        }
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if property.shorthand
            && let Expression::Identifier(reference) = &property.value
        {
            let name = reference.name.as_str().to_owned();
            if let Some(access) = self.access(reference) {
                self.consumed.insert(reference.span.start);
                self.replace(
                    reference.span.start,
                    reference.span.end,
                    format!("{name}: {access}"),
                );
            }
        }
        walk::walk_object_property(self, property);
    }

    fn visit_assignment_target_property_identifier(
        &mut self,
        property: &AssignmentTargetPropertyIdentifier<'a>,
    ) {
        let name = property.binding.name.as_str().to_owned();
        if let Some(access) = self.access(&property.binding) {
            self.consumed.insert(property.binding.span.start);
            self.replace(
                property.binding.span.start,
                property.binding.span.end,
                format!("{name}: {access}"),
            );
        }
        walk::walk_assignment_target_property_identifier(self, property);
    }

    fn visit_expression_statement(&mut self, statement: &ExpressionStatement<'a>) {
        self.statement_starts.insert(statement.span.start);
        walk::walk_expression_statement(self, statement);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(reference) = unwrap_callee_ident(&call.callee)
            && let Some(text) = self.call_target(reference)
        {
            self.consumed.insert(reference.span.start);
            self.replace(reference.span.start, reference.span.end, text);
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_tagged_template_expression(&mut self, tagged: &TaggedTemplateExpression<'a>) {
        if let Some(reference) = unwrap_callee_ident(&tagged.tag)
            && let Some(text) = self.call_target(reference)
        {
            self.consumed.insert(reference.span.start);
            self.replace(reference.span.start, reference.span.end, text);
        }
        walk::walk_tagged_template_expression(self, tagged);
    }

    fn visit_import_expression(&mut self, expression: &ImportExpression<'a>) {
        let source_start = expression.source.span().start;
        if let Some(found) = self
            .code
            .get(expression.span.start as usize..source_start as usize)
            .and_then(find_open_paren)
        {
            let open = expression.span.start + found as u32;
            let newlines = self
                .code
                .get(expression.span.start as usize..=open as usize)
                .map_or(0, newline_count);
            self.replace(
                expression.span.start,
                open + 1,
                format!("{}.dyn({},{}", self.runtime, self.id, "\n".repeat(newlines)),
            );
        }
        walk::walk_import_expression(self, expression);
    }
}
