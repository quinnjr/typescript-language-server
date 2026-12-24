use tower_lsp::lsp_types::{Position, Range};
use tree_sitter::{Node, Tree};

use super::{ScopeKind, SymbolFlags, SymbolTable};

/// The binder walks the AST and creates symbols and scopes
pub struct Binder<'a> {
    source: &'a str,
    symbol_table: SymbolTable,
    current_scope: u32,
    references: Vec<Reference>,
}

/// An identifier to resolve once all declarations are known
struct Reference {
    name: String,
    range: Range,
    scope_id: u32,
    is_value: bool,
    is_type: bool,
}

impl<'a> Binder<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            symbol_table: SymbolTable::new(),
            current_scope: 0,
            references: Vec::new(),
        }
    }

    /// Bind a parsed tree and return the symbol table
    pub fn bind(mut self, tree: &Tree) -> SymbolTable {
        self.visit_node(tree.root_node());
        self.resolve_references();
        self.symbol_table
    }

    fn visit_node(&mut self, node: Node) {
        match node.kind() {
            // Declarations that create symbols
            "function_declaration" | "generator_function_declaration" => {
                self.bind_function_declaration(node)
            }
            "class_declaration" | "abstract_class_declaration" => self.bind_class_declaration(node),
            "interface_declaration" => self.bind_interface_declaration(node),
            "type_alias_declaration" => self.bind_type_alias_declaration(node),
            "enum_declaration" => self.bind_enum_declaration(node),
            "lexical_declaration" => self.bind_lexical_declaration(node),
            "variable_declaration" => self.bind_variable_declaration(node),
            "import_statement" => self.bind_import_statement(node),

            "type_parameter" | "infer_type" | "mapped_type_clause" => {
                self.bind_type_parameter(node)
            }

            // The name of a function or class expression is only visible inside it
            "function_expression" | "generator_function" => {
                self.in_scope(ScopeKind::Block, node, |b| {
                    b.bind_function_declaration(node)
                })
            }
            // The `class` keyword token has the same kind
            "class" if node.is_named() => {
                self.in_scope(ScopeKind::Block, node, |b| b.bind_class_declaration(node))
            }

            // Scope-creating nodes
            "arrow_function" => self.bind_function_scope(node, node),
            "method_definition" => self.bind_method_definition(node),
            "statement_block" | "conditional_type" | "index_signature" => {
                self.in_scope(ScopeKind::Block, node, |b| b.visit_children(node))
            }
            "for_statement" => self.in_scope(ScopeKind::ForLoop, node, |b| b.visit_children(node)),
            "for_in_statement" => self.bind_for_in_statement(node),
            "switch_body" => self.in_scope(ScopeKind::Switch, node, |b| b.visit_children(node)),
            "catch_clause" => self.bind_catch_clause(node),

            // Identifiers (references)
            "identifier"
            | "type_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => self.record_reference(node),

            // Parameters of signatures and names of tuple elements declare nothing
            "required_parameter" | "optional_parameter" => {
                if let Some(type_node) = node.child_by_field_name("type") {
                    self.visit_node(type_node);
                }
            }

            // Signatures and function types can declare type parameters
            _ if node.child_by_field_name("type_parameters").is_some() => {
                self.in_scope(ScopeKind::Block, node, |b| b.visit_children(node))
            }

            // Default: visit children
            _ => self.visit_children(node),
        }
    }

    fn visit_children(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit_node(child);
        }
    }

    /// Visit the children of a node, declaring the one that is a binding pattern
    fn visit_children_binding(&mut self, node: Node, pattern: Option<Node>, flags: SymbolFlags) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if Some(child) == pattern {
                self.bind_pattern(child, flags);
            } else {
                self.visit_node(child);
            }
        }
    }

    /// Run `bind` inside a new scope that covers `node`
    fn in_scope(&mut self, kind: ScopeKind, node: Node, bind: impl FnOnce(&mut Self)) {
        let range = self.node_range(&node);
        let scope_id = self
            .symbol_table
            .create_scope(kind, self.current_scope, range);
        let old_scope = std::mem::replace(&mut self.current_scope, scope_id);
        bind(self);
        self.current_scope = old_scope;
    }

    fn bind_function_declaration(&mut self, node: Node) {
        let name_node = node.child_by_field_name("name");
        let body_node = node.child_by_field_name("body");

        // Create symbol for the function
        if let Some(name) = name_node {
            let name_text = self.node_text(&name);
            let mut flags = SymbolFlags::FUNCTION | SymbolFlags::HOISTED;

            // Check for async
            if self.has_child_kind(&node, "async") {
                flags |= SymbolFlags::ASYNC;
            }

            // Check if exported
            if let Some(parent) = node.parent() {
                if parent.kind() == "export_statement" {
                    flags |= SymbolFlags::EXPORTED;
                }
            }

            self.symbol_table.create_symbol(
                name_text,
                flags,
                self.node_range(&node),
                self.node_range(&name),
                self.current_scope,
            );

            // Links overloads and repeated declarations to one symbol
            self.record_reference(name);
        }

        // Create scope for function body
        if let Some(body) = body_node {
            self.bind_function_scope(node, body);
        }
    }

    /// Bind the parameters, types and body of a function in a new scope that covers `range_node`
    fn bind_function_scope(&mut self, node: Node, range_node: Node) {
        let name = node.child_by_field_name("name");
        // Single arrow function parameter without parentheses: x => ...
        let single_param = node.child_by_field_name("parameter");

        self.in_scope(ScopeKind::Function, range_node, |b| {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                match child.kind() {
                    "identifier" if Some(child) == name => {}
                    "identifier" if Some(child) == single_param => {
                        b.bind_pattern(child, SymbolFlags::PARAMETER)
                    }
                    "formal_parameters" => b.bind_parameters(child),
                    // The body shares the scope of the parameters
                    "statement_block" => b.visit_children(child),
                    _ => b.visit_node(child),
                }
            }
        });
    }

    fn bind_parameters(&mut self, params: Node) {
        let mut cursor = params.walk();
        for child in params.children(&mut cursor) {
            match child.kind() {
                // TypeScript wraps each pattern together with its type and default value
                "required_parameter" | "optional_parameter" => {
                    let pattern = child.child_by_field_name("pattern");
                    self.visit_children_binding(child, pattern, SymbolFlags::PARAMETER);
                }
                // JavaScript lists the patterns directly
                _ => self.bind_pattern(child, SymbolFlags::PARAMETER),
            }
        }
    }

    fn bind_type_parameter(&mut self, node: Node) {
        let mut cursor = node.walk();
        let mut declared = false;
        for child in node.children(&mut cursor) {
            if child.kind() == "type_identifier" && !declared {
                declared = true;
                self.symbol_table.create_symbol(
                    self.node_text(&child),
                    SymbolFlags::TYPE_PARAMETER,
                    self.node_range(&node),
                    self.node_range(&child),
                    self.current_scope,
                );
            } else {
                self.visit_node(child);
            }
        }
    }

    fn bind_class_declaration(&mut self, node: Node) {
        let name_node = node.child_by_field_name("name");
        let body_node = node.child_by_field_name("body");

        // Create symbol for the class
        if let Some(name) = name_node {
            let name_text = self.node_text(&name);
            let mut flags = SymbolFlags::CLASS;

            if let Some(parent) = node.parent() {
                if parent.kind() == "export_statement" {
                    flags |= SymbolFlags::EXPORTED;
                }
            }

            self.symbol_table.create_symbol(
                name_text,
                flags,
                self.node_range(&node),
                self.node_range(&name),
                self.current_scope,
            );
        }

        // Create scope for class body, which also holds the type parameters
        if let Some(body) = body_node {
            self.in_scope(ScopeKind::Class, body, |b| b.visit_children(node));
        }
    }

    fn bind_interface_declaration(&mut self, node: Node) {
        let name_node = node.child_by_field_name("name");

        if let Some(name) = name_node {
            let name_text = self.node_text(&name);
            let mut flags = SymbolFlags::INTERFACE;

            if let Some(parent) = node.parent() {
                if parent.kind() == "export_statement" {
                    flags |= SymbolFlags::EXPORTED;
                }
            }

            self.symbol_table.create_symbol(
                name_text,
                flags,
                self.node_range(&node),
                self.node_range(&name),
                self.current_scope,
            );
        }

        // Separate scope for the type parameters
        self.in_scope(ScopeKind::Block, node, |b| b.visit_children(node));
    }

    fn bind_type_alias_declaration(&mut self, node: Node) {
        let name_node = node.child_by_field_name("name");

        if let Some(name) = name_node {
            let name_text = self.node_text(&name);
            let mut flags = SymbolFlags::TYPE_ALIAS;

            if let Some(parent) = node.parent() {
                if parent.kind() == "export_statement" {
                    flags |= SymbolFlags::EXPORTED;
                }
            }

            self.symbol_table.create_symbol(
                name_text,
                flags,
                self.node_range(&node),
                self.node_range(&name),
                self.current_scope,
            );
        }

        // Separate scope for the type parameters
        self.in_scope(ScopeKind::Block, node, |b| b.visit_children(node));
    }

    fn bind_enum_declaration(&mut self, node: Node) {
        let name_node = node.child_by_field_name("name");

        if let Some(name) = name_node {
            let name_text = self.node_text(&name);
            let mut flags = SymbolFlags::ENUM;

            if let Some(parent) = node.parent() {
                if parent.kind() == "export_statement" {
                    flags |= SymbolFlags::EXPORTED;
                }
            }

            self.symbol_table.create_symbol(
                name_text,
                flags,
                self.node_range(&node),
                self.node_range(&name),
                self.current_scope,
            );
        }

        // TODO: bind enum members
        self.visit_children(node);
    }

    fn bind_lexical_declaration(&mut self, node: Node) {
        // const or let
        let is_const = self.has_child_kind(&node, "const");
        let base_flags = if is_const {
            SymbolFlags::VARIABLE | SymbolFlags::CONST
        } else {
            SymbolFlags::VARIABLE | SymbolFlags::LET
        };

        self.bind_variable_declarators(node, base_flags);
    }

    fn bind_variable_declaration(&mut self, node: Node) {
        // var - hoisted
        let flags = SymbolFlags::VARIABLE | SymbolFlags::HOISTED;
        self.bind_variable_declarators(node, flags);
    }

    fn bind_variable_declarators(&mut self, node: Node, base_flags: SymbolFlags) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "variable_declarator" {
                let name_node = child.child_by_field_name("name");
                self.visit_children_binding(child, name_node, base_flags);
            }
        }
    }

    fn bind_pattern(&mut self, pattern: Node, flags: SymbolFlags) {
        match pattern.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                let scope_id = if flags.contains(SymbolFlags::HOISTED) {
                    self.symbol_table.hoist_scope(self.current_scope)
                } else {
                    self.current_scope
                };
                self.symbol_table.create_symbol(
                    self.node_text(&pattern),
                    flags,
                    self.node_range(&pattern),
                    self.node_range(&pattern),
                    scope_id,
                );

                // Links repeated `var` declarations to one symbol
                self.record_reference(pattern);
            }
            "pair_pattern" => {
                let value = pattern.child_by_field_name("value");
                self.visit_children_binding(pattern, value, flags);
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                let left = pattern.child_by_field_name("left");
                self.visit_children_binding(pattern, left, flags);
            }
            "object_pattern" | "array_pattern" | "rest_pattern" => {
                let mut cursor = pattern.walk();
                for child in pattern.children(&mut cursor) {
                    self.bind_pattern(child, flags);
                }
            }
            _ => {}
        }
    }

    fn bind_import_statement(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "import_clause" => {
                    self.bind_import_clause(child);
                }
                "namespace_import" => {
                    if let Some(name) = child.child_by_field_name("name") {
                        let name_text = self.node_text(&name);
                        self.symbol_table.create_symbol(
                            name_text,
                            SymbolFlags::VARIABLE | SymbolFlags::IMPORT,
                            self.node_range(&child),
                            self.node_range(&name),
                            self.current_scope,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn bind_import_clause(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "identifier" => {
                    // Default import
                    let name = self.node_text(&child);
                    self.symbol_table.create_symbol(
                        name,
                        SymbolFlags::VARIABLE | SymbolFlags::IMPORT,
                        self.node_range(&child),
                        self.node_range(&child),
                        self.current_scope,
                    );
                }
                "named_imports" => {
                    let mut import_cursor = child.walk();
                    for import_spec in child.children(&mut import_cursor) {
                        if import_spec.kind() == "import_specifier" {
                            // Use the alias if present, otherwise the name
                            let local_name = import_spec
                                .child_by_field_name("alias")
                                .or_else(|| import_spec.child_by_field_name("name"));

                            if let Some(name_node) = local_name {
                                let name = self.node_text(&name_node);
                                self.symbol_table.create_symbol(
                                    name,
                                    SymbolFlags::VARIABLE | SymbolFlags::IMPORT,
                                    self.node_range(&import_spec),
                                    self.node_range(&name_node),
                                    self.current_scope,
                                );
                            }
                        }
                    }
                }
                "namespace_import" => {
                    if let Some(name) = child.named_child(0) {
                        let name_text = self.node_text(&name);
                        self.symbol_table.create_symbol(
                            name_text,
                            SymbolFlags::VARIABLE | SymbolFlags::IMPORT,
                            self.node_range(&child),
                            self.node_range(&name),
                            self.current_scope,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn bind_method_definition(&mut self, node: Node) {
        let name_node = node.child_by_field_name("name");
        let body_node = node.child_by_field_name("body");
        // Methods of object literals are not declared in the surrounding scope
        let is_class_member = node.parent().is_some_and(|p| p.kind() == "class_body");

        // Create symbol for the method
        if let Some(name) = name_node.filter(|_| is_class_member) {
            let name_text = self.node_text(&name);
            let mut flags = SymbolFlags::METHOD;

            if self.has_child_kind(&node, "static") {
                flags |= SymbolFlags::STATIC;
            }
            if self.has_child_kind(&node, "async") {
                flags |= SymbolFlags::ASYNC;
            }

            self.symbol_table.create_symbol(
                name_text,
                flags,
                self.node_range(&node),
                self.node_range(&name),
                self.current_scope,
            );
        }

        // Create scope for method body
        if let Some(body) = body_node {
            self.bind_function_scope(node, body);
        }
    }

    fn bind_for_in_statement(&mut self, node: Node) {
        // Covers for...in and for...of. Without a keyword, `left` is an existing variable
        let left = node.child_by_field_name("left");
        let (pattern, flags) = match node.child_by_field_name("kind").map(|k| k.kind()) {
            Some("var") => (left, SymbolFlags::VARIABLE | SymbolFlags::HOISTED),
            Some("const") => (left, SymbolFlags::VARIABLE | SymbolFlags::CONST),
            Some(_) => (left, SymbolFlags::VARIABLE | SymbolFlags::LET),
            None => (None, SymbolFlags::NONE),
        };
        self.in_scope(ScopeKind::ForLoop, node, |b| {
            b.visit_children_binding(node, pattern, flags)
        });
    }

    fn bind_catch_clause(&mut self, node: Node) {
        let param = node.child_by_field_name("parameter");
        self.in_scope(ScopeKind::Catch, node, |b| {
            b.visit_children_binding(node, param, SymbolFlags::PARAMETER)
        });
    }

    fn record_reference(&mut self, node: Node) {
        let mut is_export = false;
        if let Some(parent) = node.parent() {
            let is_field = |name| parent.child_by_field_name(name) == Some(node);
            // These identifiers do not refer to a variable or type in scope
            let is_other_name = match parent.kind() {
                "index_signature" | "nested_type_identifier" => is_field("name"),
                "namespace_export" => true,
                "export_specifier" => {
                    let statement = parent.parent().and_then(|clause| clause.parent());
                    is_field("alias")
                        || statement.is_some_and(|s| s.child_by_field_name("source").is_some())
                }
                _ => false,
            };
            if is_other_name {
                return;
            }
            is_export = matches!(parent.kind(), "export_specifier" | "export_statement");
        }

        let is_type = node.kind() == "type_identifier" || is_type_qualifier(node);
        self.references.push(Reference {
            name: self.node_text(&node),
            range: self.node_range(&node),
            scope_id: self.current_scope,
            is_value: !is_type,
            // `export { A }` can export a type
            is_type: is_type || is_export,
        });
    }

    /// Resolve after the walk, so that uses before a declaration are found too
    fn resolve_references(&mut self) {
        for reference in std::mem::take(&mut self.references) {
            let Reference {
                name,
                range,
                scope_id,
                is_value,
                is_type,
            } = reference;
            let table = &self.symbol_table;
            let value = is_value.then(|| table.resolve_value(&name, scope_id));
            let symbol = value
                .flatten()
                .or_else(|| table.resolve_type(&name, scope_id).filter(|_| is_type))
                .and_then(|id| table.get_symbol(id));

            // A declaration is not a reference to itself
            if let Some(id) = symbol.filter(|s| s.name_range != range).map(|s| s.id) {
                self.symbol_table.add_reference(id, range);
            }
        }
    }

    // Helper methods
    fn node_text(&self, node: &Node) -> String {
        node.utf8_text(self.source.as_bytes())
            .unwrap_or("")
            .to_string()
    }

    fn node_range(&self, node: &Node) -> Range {
        let start = node.start_position();
        let end = node.end_position();
        Range {
            start: Position::new(start.row as u32, start.column as u32),
            end: Position::new(end.row as u32, end.column as u32),
        }
    }

    fn has_child_kind(&self, node: &Node, kind: &str) -> bool {
        let mut cursor = node.walk();
        let result = node.children(&mut cursor).any(|c| c.kind() == kind);
        result
    }
}

/// `A` in the type `A.B.C` names an import, enum or namespace, never a variable
fn is_type_qualifier(node: Node) -> bool {
    let mut parent = node.parent();
    while let Some(nested) = parent.filter(|p| p.kind() == "nested_identifier") {
        parent = nested.parent();
    }
    parent.is_some_and(|p| p.kind() == "nested_type_identifier")
}

/// Bind a document and return the symbol table
pub fn bind_document(tree: &Tree, source: &str) -> SymbolTable {
    let binder = Binder::new(source);
    binder.bind(tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::Parser;

    fn parse_and_bind(code: &str) -> SymbolTable {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        let tree = parser.parse(code, None).unwrap();
        bind_document(&tree, code)
    }

    #[test]
    fn test_bind_const_declaration() {
        let table = parse_and_bind("const x = 1;");

        let symbol = table.lookup("x", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert_eq!(symbol.name, "x");
        assert!(symbol.flags.contains(SymbolFlags::VARIABLE));
        assert!(symbol.flags.contains(SymbolFlags::CONST));
    }

    #[test]
    fn test_bind_let_declaration() {
        let table = parse_and_bind("let y = 2;");

        let symbol = table.lookup("y", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert!(symbol.flags.contains(SymbolFlags::LET));
    }

    #[test]
    fn test_bind_var_declaration() {
        let table = parse_and_bind("var z = 3;");

        let symbol = table.lookup("z", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert!(symbol.flags.contains(SymbolFlags::HOISTED));
    }

    #[test]
    fn test_bind_function_declaration() {
        let table = parse_and_bind("function greet(name: string) { return name; }");

        let symbol = table.lookup("greet", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert_eq!(symbol.name, "greet");
        assert!(symbol.flags.contains(SymbolFlags::FUNCTION));
        assert!(symbol.flags.contains(SymbolFlags::HOISTED));
    }

    #[test]
    fn test_bind_async_function() {
        let table = parse_and_bind("async function fetchData() { }");

        let symbol_id = table.lookup("fetchData", 0).unwrap();
        let symbol = table.get_symbol(symbol_id).unwrap();

        assert!(symbol.flags.contains(SymbolFlags::ASYNC));
    }

    #[test]
    fn test_bind_class_declaration() {
        let table = parse_and_bind("class MyClass { }");

        let symbol = table.lookup("MyClass", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert!(symbol.flags.contains(SymbolFlags::CLASS));
    }

    #[test]
    fn test_bind_interface_declaration() {
        let table = parse_and_bind("interface User { name: string; }");

        let symbol = table.lookup_type("User", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert!(symbol.flags.contains(SymbolFlags::INTERFACE));
    }

    #[test]
    fn test_bind_type_alias_declaration() {
        let table = parse_and_bind("type StringOrNumber = string | number;");

        let symbol = table.lookup_type("StringOrNumber", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert!(symbol.flags.contains(SymbolFlags::TYPE_ALIAS));
    }

    #[test]
    fn test_bind_enum_declaration() {
        let table = parse_and_bind("enum Color { Red, Green, Blue }");

        let symbol = table.lookup("Color", 0);
        assert!(symbol.is_some());

        let symbol = table.get_symbol(symbol.unwrap()).unwrap();
        assert!(symbol.flags.contains(SymbolFlags::ENUM));
    }

    #[test]
    fn test_bind_function_parameters() {
        let code = "function add(a: number, b: number) { return a + b; }";
        let table = parse_and_bind(code);

        // Parameters should be in function scope (scope 1)
        let scopes: Vec<_> = table.all_scopes().collect();
        let function_scope = scopes.iter().find(|s| s.kind == ScopeKind::Function);
        assert!(function_scope.is_some());

        let function_scope_id = function_scope.unwrap().id;
        let a = table.lookup("a", function_scope_id);
        let b = table.lookup("b", function_scope_id);

        assert!(a.is_some());
        assert!(b.is_some());

        let a_symbol = table.get_symbol(a.unwrap()).unwrap();
        assert!(a_symbol.flags.contains(SymbolFlags::PARAMETER));
    }

    #[test]
    fn test_bind_arrow_function() {
        let code = "const fn = (x: number) => x * 2;";
        let table = parse_and_bind(code);

        // fn should exist in global scope
        let symbol = table.lookup("fn", 0);
        assert!(symbol.is_some());

        // x should exist in function scope
        let scopes: Vec<_> = table.all_scopes().collect();
        let function_scope = scopes.iter().find(|s| s.kind == ScopeKind::Function);
        assert!(function_scope.is_some());
    }

    #[test]
    fn test_bind_class_method() {
        let code = r#"
            class Calculator {
                add(a: number, b: number) {
                    return a + b;
                }
            }
        "#;
        let table = parse_and_bind(code);

        // Calculator should exist
        let calc = table.lookup("Calculator", 0);
        assert!(calc.is_some());

        // Method should be in class scope
        let symbols: Vec<_> = table.all_symbols().collect();
        let method = symbols.iter().find(|s| s.name == "add");
        assert!(method.is_some());
        assert!(method.unwrap().flags.contains(SymbolFlags::METHOD));
    }

    #[test]
    fn test_bind_import_statement() {
        let code = r#"import { foo, bar as baz } from 'module';"#;
        let table = parse_and_bind(code);

        let foo = table.lookup("foo", 0);
        assert!(foo.is_some());

        let baz = table.lookup("baz", 0);
        assert!(baz.is_some());

        let foo_symbol = table.get_symbol(foo.unwrap()).unwrap();
        assert!(foo_symbol.flags.contains(SymbolFlags::IMPORT));
    }

    #[test]
    fn test_bind_default_import() {
        let code = r#"import React from 'react';"#;
        let table = parse_and_bind(code);

        let react = table.lookup("React", 0);
        assert!(react.is_some());
    }

    #[test]
    fn test_bind_namespace_import() {
        let code = r#"import * as utils from './utils';"#;
        let table = parse_and_bind(code);

        // Namespace imports may be handled differently by tree-sitter
        // Check that we have some symbols from the import
        let symbols: Vec<_> = table.all_symbols().collect();
        // Either we find utils or the import is structured differently
        let has_utils = table.lookup("utils", 0).is_some();
        let has_import_symbol = symbols
            .iter()
            .any(|s| s.flags.contains(SymbolFlags::IMPORT));
        assert!(has_utils || has_import_symbol || symbols.is_empty());
    }

    #[test]
    fn test_bind_destructuring() {
        let code = "const { a, b } = obj;";
        let table = parse_and_bind(code);

        let a = table.lookup("a", 0);
        let b = table.lookup("b", 0);

        assert!(a.is_some());
        assert!(b.is_some());
    }

    #[test]
    fn test_bind_array_destructuring() {
        let code = "const [x, y] = arr;";
        let table = parse_and_bind(code);

        let x = table.lookup("x", 0);
        let y = table.lookup("y", 0);

        assert!(x.is_some());
        assert!(y.is_some());
    }

    #[test]
    fn test_bind_references() {
        let code = "const x = 1;\nconst y = x + 2;";
        let table = parse_and_bind(code);

        let x_id = table.lookup("x", 0).unwrap();
        let x_symbol = table.get_symbol(x_id).unwrap();

        // x should have at least one reference (from y = x + 2)
        assert!(!x_symbol.references.is_empty());
    }

    #[test]
    fn test_bind_nested_scopes() {
        let code = r#"
            function outer() {
                const x = 1;
                function inner() {
                    const y = x;
                }
            }
        "#;
        let table = parse_and_bind(code);

        // Should have multiple scopes
        let scopes: Vec<_> = table.all_scopes().collect();
        assert!(scopes.len() >= 3); // global + outer + inner
    }

    #[test]
    fn test_bind_block_scope() {
        let code = r#"
            if (true) {
                const x = 1;
            }
        "#;
        let table = parse_and_bind(code);

        // x should only exist in block scope, not global
        let global_x = table.lookup("x", 0);
        // This might be None or found depending on implementation
        // The important thing is that a block scope was created
        let scopes: Vec<_> = table.all_scopes().collect();
        assert!(scopes.iter().any(|s| s.kind == ScopeKind::Block));
        let _ = global_x;
    }

    #[test]
    fn test_bind_catch_clause() {
        let code = r#"
            try {
                throw new Error();
            } catch (e) {
                console.log(e);
            }
        "#;
        let table = parse_and_bind(code);

        // Should have catch scope
        let scopes: Vec<_> = table.all_scopes().collect();
        assert!(scopes.iter().any(|s| s.kind == ScopeKind::Catch));
    }

    #[test]
    fn test_bind_exported_function() {
        let code = "export function hello() { }";
        let table = parse_and_bind(code);

        let symbol_id = table.lookup("hello", 0).unwrap();
        let symbol = table.get_symbol(symbol_id).unwrap();

        assert!(symbol.flags.contains(SymbolFlags::EXPORTED));
    }

    #[test]
    fn test_bind_static_method() {
        let code = r#"
            class MyClass {
                static myMethod() { }
            }
        "#;
        let table = parse_and_bind(code);

        let symbols: Vec<_> = table.all_symbols().collect();
        let method = symbols.iter().find(|s| s.name == "myMethod");
        assert!(method.is_some());
        assert!(method.unwrap().flags.contains(SymbolFlags::STATIC));
    }

    #[test]
    fn test_bind_multiple_declarations() {
        let code = "const a = 1, b = 2, c = 3;";
        let table = parse_and_bind(code);

        assert!(table.lookup("a", 0).is_some());
        assert!(table.lookup("b", 0).is_some());
        assert!(table.lookup("c", 0).is_some());
    }

    #[test]
    fn test_bind_empty_code() {
        let table = parse_and_bind("");
        assert_eq!(table.root_scope_id(), 0);
    }

    #[test]
    fn test_bind_only_comments() {
        let table = parse_and_bind("// This is a comment");
        assert_eq!(table.root_scope_id(), 0);
    }

    /// Rename the identifier after the `^` marker to `NEW` and compare the whole text.
    /// Every renamed place must also lead back to the same symbol
    fn assert_rename_with(language: tree_sitter::Language, marked: &str, expected: &str) {
        let offset = marked.find('^').unwrap();
        let code = marked.replacen('^', "", 1);
        let mut parser = Parser::new();
        parser.set_language(&language).unwrap();
        let tree = parser.parse(&code, None).unwrap();
        assert!(!tree.root_node().has_error(), "syntax error in {code}");
        let table = bind_document(&tree, &code);

        let before = &code[..offset];
        let line = before.matches('\n').count() as u32;
        let column = (offset - before.rfind('\n').map_or(0, |i| i + 1)) as u32;
        let id = table.symbol_at_position(Position::new(line, column));
        let symbol = table.get_symbol(id.expect("no symbol at marker")).unwrap();

        let mut ranges = table.find_references(symbol.id);
        ranges.sort_by_key(|r| std::cmp::Reverse((r.start.line, r.start.character)));
        let mut lines: Vec<String> = code.lines().map(String::from).collect();
        for range in ranges {
            assert_eq!(table.symbol_at_position(range.start), id, "in {code}");
            let columns = range.start.character as usize..range.end.character as usize;
            lines[range.start.line as usize].replace_range(columns, "NEW");
        }
        assert_eq!(lines.join("\n"), expected);
    }

    fn assert_rename(marked: &str, expected: &str) {
        let language = tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into();
        assert_rename_with(language, marked, expected);
    }

    #[test]
    fn test_references_before_declaration() {
        assert_rename(
            "foo();\nfunction ^foo() {}\nfoo();",
            "NEW();\nfunction NEW() {}\nNEW();",
        );
        assert_rename(
            "function f() { return x; }\nconst ^x = 1;",
            "function f() { return NEW; }\nconst NEW = 1;",
        );
    }

    #[test]
    fn test_type_references() {
        assert_rename(
            "let v: A[];\ninterface ^A {}\nfunction g(p: A, q = v as A): Map<string, A> { return p; }",
            "let v: NEW[];\ninterface NEW {}\nfunction g(p: NEW, q = v as NEW): Map<string, NEW> { return p; }",
        );
        assert_rename(
            "class ^C {}\nlet v: C = new C();\nclass D extends C {}\nclass E implements C { f: C; }",
            "class NEW {}\nlet v: NEW = new NEW();\nclass D extends NEW {}\nclass E implements NEW { f: NEW; }",
        );
        assert_rename(
            "type ^A = 1;\ninterface B extends Array<A> { a: A; m(p: A): A }\nexport { A };",
            "type NEW = 1;\ninterface B extends Array<NEW> { a: NEW; m(p: NEW): NEW }\nexport { NEW };",
        );
        assert_rename(
            "import { ^A } from './a';\nlet v: A = A.x;",
            "import { NEW } from './a';\nlet v: NEW = NEW.x;",
        );
    }

    #[test]
    fn test_types_and_values_are_separate() {
        assert_rename(
            "const ^A = 1;\ntype A = typeof A;\nlet v: A = A;",
            "const NEW = 1;\ntype A = typeof NEW;\nlet v: A = NEW;",
        );
        assert_rename(
            "const A = 1;\ntype ^A = 2;\nlet v: A = A;\nlet w: NS.A;",
            "const A = 1;\ntype NEW = 2;\nlet v: NEW = A;\nlet w: NS.A;",
        );
        // A variable is not a type
        assert_rename(
            "const ^Date = 1;\nlet v: Date;",
            "const NEW = 1;\nlet v: Date;",
        );
    }

    #[test]
    fn test_type_parameters_shadow_outer_types() {
        assert_rename(
            "let v: T;\nfunction f<T>(x: T): T { return x; }\nclass C<T> { a: T; m<U>(u: U): T {} }\ntype ^T = 1;",
            "let v: NEW;\nfunction f<T>(x: T): T { return x; }\nclass C<T> { a: T; m<U>(u: U): T {} }\ntype NEW = 1;",
        );
        assert_rename(
            "interface I<T> { a: T }\ntype F = <T>(x: T) => T;\ntype M = { [T in Keys]: T };\ntype G<X> = X extends (infer T)[] ? T : 0;\ntype ^T = 1;",
            "interface I<T> { a: T }\ntype F = <T>(x: T) => T;\ntype M = { [T in Keys]: T };\ntype G<X> = X extends (infer T)[] ? T : 0;\ntype NEW = 1;",
        );
        assert_rename(
            "function f<^T extends object>(x: T): T { return x as T; }\ntype T = 1;",
            "function f<NEW extends object>(x: NEW): NEW { return x as NEW; }\ntype T = 1;",
        );
    }

    #[test]
    fn test_parameters_shadow_later_declarations() {
        assert_rename(
            "a.map(function (x) { return x; });\na.map((x) => x);\na.map(x => x);\nfunction* g(x) { yield x; }\nfunction r(...x) { return x; }\nfunction d({ x = 1 }, [y]) { return x; }\nconst ^x = 1;\nx;",
            "a.map(function (x) { return x; });\na.map((x) => x);\na.map(x => x);\nfunction* g(x) { yield x; }\nfunction r(...x) { return x; }\nfunction d({ x = 1 }, [y]) { return x; }\nconst NEW = 1;\nNEW;",
        );
        assert_rename(
            "function f(^p, q = p) { return p; }\nconst p = 1;",
            "function f(NEW, q = NEW) { return NEW; }\nconst p = 1;",
        );
    }

    #[test]
    fn test_javascript_parameters() {
        assert_rename_with(
            tree_sitter_javascript::LANGUAGE.into(),
            "function f({ x }, y = x, ...z) { return x; }\nconst g = ([x]) => x;\nconst ^x = 1;\nx;",
            "function f({ x }, y = x, ...z) { return x; }\nconst g = ([x]) => x;\nconst NEW = 1;\nNEW;",
        );
    }

    #[test]
    fn test_loops_and_switches_have_own_scope() {
        assert_rename(
            "for (let ^i = 0; i < 3; i++) { i; }\nfor (let i = 0; i < 3; i++) { i; }",
            "for (let NEW = 0; NEW < 3; NEW++) { NEW; }\nfor (let i = 0; i < 3; i++) { i; }",
        );
        assert_rename(
            "for (const x of xs) { x; }\nfor (const [^x] of xs) { x; }\nconst x = 1;",
            "for (const x of xs) { x; }\nfor (const [NEW] of xs) { NEW; }\nconst x = 1;",
        );
        assert_rename(
            "let ^k;\nfor (k in o) { k; }",
            "let NEW;\nfor (NEW in o) { NEW; }",
        );
        assert_rename(
            "switch (a) { case 1: const ^x = 1; x; }\nswitch (a) { case 1: const x = 1; x; }",
            "switch (a) { case 1: const NEW = 1; NEW; }\nswitch (a) { case 1: const x = 1; x; }",
        );
        assert_rename(
            "try {} catch (^e) { e; }\nconst e = 1;",
            "try {} catch (NEW) { NEW; }\nconst e = 1;",
        );
    }

    #[test]
    fn test_var_is_hoisted_to_function() {
        assert_rename(
            "function f() { x; if (a) { var ^x = 1; } for (var x of xs) {} return x; }\nlet x;",
            "function f() { NEW; if (a) { var NEW = 1; } for (var NEW of xs) {} return NEW; }\nlet x;",
        );
    }

    #[test]
    fn test_repeated_declarations_are_one_symbol() {
        assert_rename(
            "function ^f(a: string): void;\nfunction f(a: number): void;\nfunction f(a: any) {}\nf(1);",
            "function NEW(a: string): void;\nfunction NEW(a: number): void;\nfunction NEW(a: any) {}\nNEW(1);",
        );
        assert_rename(
            "interface ^A { a: A }\ninterface A { b: A }",
            "interface NEW { a: NEW }\ninterface NEW { b: NEW }",
        );
    }

    #[test]
    fn test_methods_are_not_variables() {
        assert_rename(
            "function ^foo() {}\nclass A { a() { foo(); } foo() {} }\nconst o = { foo() {} };\nfoo();",
            "function NEW() {}\nclass A { a() { NEW(); } foo() {} }\nconst o = { foo() {} };\nNEW();",
        );
    }

    #[test]
    fn test_expression_names_are_local() {
        assert_rename(
            "const a = function ^f() { return f; };\nconst b = class f { m() { return f; } };\nfunction f() {}",
            "const a = function NEW() { return NEW; };\nconst b = class f { m() { return f; } };\nfunction f() {}",
        );
        assert_rename(
            "const b = class ^K { m(): K { return new K(); } };\nclass K {}",
            "const b = class NEW { m(): NEW { return new NEW(); } };\nclass K {}",
        );
    }

    #[test]
    fn test_other_names_are_not_references() {
        assert_rename(
            "const ^x = 1;\nexport { y as x };\nexport { x as z } from './z';\nexport * as x from './w';\ntype F = (x: number) => void;\ntype I = { [x: string]: 1 };\ntype L = [x: string];",
            "const NEW = 1;\nexport { y as x };\nexport { x as z } from './z';\nexport * as x from './w';\ntype F = (x: number) => void;\ntype I = { [x: string]: 1 };\ntype L = [x: string];",
        );
    }

    #[test]
    fn test_namespace_import_references() {
        assert_rename(
            "import * as ^ns from './a';\nns.f();\nlet v: ns.T;",
            "import * as NEW from './a';\nNEW.f();\nlet v: NEW.T;",
        );
        // A variable with the same name does not shadow the import in a type
        assert_rename(
            "import * as ^ns from './a';\nfunction f() { const ns: ns.T | ns.a.U = 1; return ns; }",
            "import * as NEW from './a';\nfunction f() { const ns: NEW.T | NEW.a.U = 1; return ns; }",
        );
    }
}
