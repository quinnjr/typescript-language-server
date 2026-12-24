//! Go to definition for imported names: follows the import, and any re-exports, to the
//! declaration in another file

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use tower_lsp::lsp_types::{Location, Position, Range, Url};
use tree_sitter::Node;

use crate::analysis::{Symbol, SymbolFlags};
use crate::document::Document;
use crate::parser::SourceParser;
use crate::position::{Utf16Columns, point_at};
use crate::resolution::ModuleResolver;

/// A name that another module exports
pub struct ImportedName {
    specifier: String,
    /// `None` for the module itself, as in `import * as ns`
    name: Option<String>,
}

/// Where an exported name leads
enum Export {
    Here(Range),
    From(ImportedName),
    /// `export * from`: the name can be in any of these modules
    AnyOf(Vec<String>),
}

/// Get the imported name that the identifier at a position refers to
pub fn get_imported_name(doc: &Document, position: Position) -> Option<ImportedName> {
    let table = doc.symbol_table.as_ref()?;
    imported_name(doc, table.get_symbol(table.symbol_at_position(position)?)?)
}

/// Find the declaration of an imported name. `read` returns the content of a file
pub fn find_definition(
    import: ImportedName,
    uri: &Url,
    read: &impl Fn(&Path) -> Option<String>,
) -> Option<Location> {
    follow(import, &uri.to_file_path().ok()?, read, &mut HashSet::new())
}

fn follow(
    import: ImportedName,
    from_file: &Path,
    read: &impl Fn(&Path) -> Option<String>,
    visited: &mut HashSet<(PathBuf, Option<String>)>,
) -> Option<Location> {
    let resolved = ModuleResolver::for_file(from_file).resolve(&import.specifier, from_file)?;
    // Parsing the URL again removes `..` segments
    let uri = Url::parse(Url::from_file_path(resolved.path).ok()?.as_str()).ok()?;
    let path = uri.to_file_path().ok()?;

    // Modules can re-export each other in a circle
    if !visited.insert((path.clone(), import.name.clone())) {
        return None;
    }
    let Some(name) = import.name else {
        return Some(Location::new(uri, Range::default()));
    };

    let doc = Document::new(&uri, read(&path)?, 0, &mut SourceParser::default());
    match find_export(&doc, &name)? {
        Export::Here(range) => Some(Location::new(uri, range)),
        Export::From(next) => follow(next, &path, read, visited),
        Export::AnyOf(specifiers) => specifiers.into_iter().find_map(|specifier| {
            let name = Some(name.clone());
            follow(ImportedName { specifier, name }, &path, read, visited)
        }),
    }
}

/// The module and name behind a symbol that an import statement declares
fn imported_name(doc: &Document, symbol: &Symbol) -> Option<ImportedName> {
    if !symbol.flags.contains(SymbolFlags::IMPORT) {
        return None;
    }
    let point = point_at(&doc.content, symbol.name_range.start);
    let node = doc
        .tree
        .as_ref()?
        .root_node()
        .named_descendant_for_point_range(point, point)?;
    let parent = node.parent()?;
    let name = match parent.kind() {
        "import_specifier" => Some(text(doc, parent.child_by_field_name("name")?)),
        "import_clause" => Some("default".to_string()),
        _ => None,
    };

    let mut statement = parent;
    while statement.kind() != "import_statement" {
        statement = statement.parent()?;
    }
    let specifier = text(doc, statement.child_by_field_name("source")?);
    Some(ImportedName { specifier, name })
}

/// Find what a module exports under a name
fn find_export(doc: &Document, name: &str) -> Option<Export> {
    let root = doc.tree.as_ref()?.root_node();
    let columns = Utf16Columns::new(&doc.content);
    let mut star_exports = Vec::new();

    let mut cursor = root.walk();
    for statement in root.children(&mut cursor) {
        if statement.kind() != "export_statement" {
            continue;
        }
        let source = statement.child_by_field_name("source");
        let mut statement_cursor = statement.walk();
        let children: Vec<Node> = statement.children(&mut statement_cursor).collect();

        if children.iter().any(|c| c.kind() == "default") {
            if name == "default" {
                let exported = statement
                    .child_by_field_name("value")
                    .or_else(|| statement.child_by_field_name("declaration"))?;
                if exported.kind() == "identifier" {
                    return local_export(doc, &text(doc, exported));
                }
                let target = exported.child_by_field_name("name").unwrap_or(exported);
                return Some(Export::Here(columns.range(&target)));
            }
        } else if let Some(declaration) = statement.child_by_field_name("declaration") {
            // Functions, classes, types and namespaces have a name of their own
            let named = match declaration.kind() {
                "ambient_declaration" => declaration.named_child(0),
                _ => Some(declaration),
            };
            if let Some(node) = named.and_then(|d| d.child_by_field_name("name")) {
                if text(doc, node) == name {
                    return Some(Export::Here(columns.range(&node)));
                }
            }

            // Variables, which can be inside a destructuring pattern
            let range = columns.range(&declaration);
            if let Some(Export::Here(found)) = local_export(doc, name) {
                if range.start <= found.start && found.end <= range.end {
                    return Some(Export::Here(found));
                }
            }
        }

        for child in children {
            match child.kind() {
                "export_clause" => {
                    let mut clause_cursor = child.walk();
                    for specifier in child.named_children(&mut clause_cursor) {
                        let Some(local) = specifier.child_by_field_name("name") else {
                            continue;
                        };
                        let exported = specifier.child_by_field_name("alias").unwrap_or(local);
                        if text(doc, exported) != name {
                            continue;
                        }
                        let local = text(doc, local);
                        return match source {
                            Some(source) => Some(Export::From(ImportedName {
                                specifier: text(doc, source),
                                name: Some(local),
                            })),
                            None => local_export(doc, &local),
                        };
                    }
                }
                "namespace_export" if text(doc, child.named_child(0)?) == name => {
                    let specifier = text(doc, source?);
                    let name = None;
                    return Some(Export::From(ImportedName { specifier, name }));
                }
                "*" => star_exports.extend(source.map(|s| text(doc, s))),
                _ => {}
            }
        }
    }

    // `export *` does not include the default export
    (name != "default").then_some(Export::AnyOf(star_exports))
}

/// Follow a name at the top level of a module
fn local_export(doc: &Document, name: &str) -> Option<Export> {
    let table = doc.symbol_table.as_ref()?;
    let scope = table.root_scope_id();
    let id = table
        .resolve_value(name, scope)
        .or_else(|| table.resolve_type(name, scope))?;
    let symbol = table.get_symbol(id)?;
    match imported_name(doc, symbol) {
        Some(import) => Some(Export::From(import)),
        None => Some(Export::Here(symbol.name_range)),
    }
}

/// Source text of a node, without the quotes of a string
fn text(doc: &Document, node: Node) -> String {
    let text = node.utf8_text(doc.content.as_bytes()).unwrap_or("");
    text.trim_matches(['"', '\'']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Go to the definition of the identifier after the `^` marker in the first file.
    /// Returns the target as `file:line:character`
    fn definition(files: &[(&str, &str)]) -> Option<String> {
        let dir = TempDir::new().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content.replacen('^', "", 1)).unwrap();
        }
        let (main, marked) = files[0];
        let before = &marked[..marked.find('^').unwrap()];
        let line = before.matches('\n').count();
        let character = before.lines().last().map_or(0, str::len);
        let character = if before.ends_with('\n') { 0 } else { character };

        let uri = Url::from_file_path(dir.path().join(main)).unwrap();
        let source = marked.replacen('^', "", 1);
        let doc = Document::new(&uri, source, 0, &mut SourceParser::default());
        let import = get_imported_name(&doc, Position::new(line as u32, character as u32))?;
        let location = find_definition(import, &uri, &|path| fs::read_to_string(path).ok())?;

        let root = Url::from_directory_path(dir.path()).unwrap();
        let start = location.range.start;
        let file = root.make_relative(&location.uri).unwrap();
        Some(format!("{file}:{}:{}", start.line, start.character))
    }

    fn assert_definition(files: &[(&str, &str)], expected: &str) {
        assert_eq!(definition(files).as_deref(), Some(expected), "{files:?}");
    }

    #[test]
    fn test_named_imports() {
        let user = "/* é */ export interface User {}\nexport const { a, b: c } = {}, d = 1;\nexport declare function f(): void;\nexport namespace NS {}";
        for (main, expected) in [
            (
                "import { User } from './user';\nlet u: ^User;",
                "user.ts:0:25",
            ),
            ("import { ^User } from './user';", "user.ts:0:25"),
            (
                "import { User as U } from './user';\nlet u: ^U;",
                "user.ts:0:25",
            ),
            ("import { c } from './user';\n^c;", "user.ts:1:21"),
            ("import { d } from './user';\n^d;", "user.ts:1:31"),
            ("import { f } from './user';\n^f();", "user.ts:2:24"),
            ("import { NS } from './user';\n^NS.x;", "user.ts:3:17"),
            ("import * as user from './user';\n^user.d;", "user.ts:0:0"),
        ] {
            assert_definition(&[("main.ts", main), ("user.ts", user)], expected);
        }
    }

    #[test]
    fn test_default_imports() {
        let main = ("main.ts", "import ^a from './a';");
        for (module, expected) in [
            ("export default function f() {}", "a.ts:0:24"),
            ("export default class C {}", "a.ts:0:21"),
            ("const x = 1;\nexport default x;", "a.ts:0:6"),
            ("interface X {}\nexport default X;", "a.ts:0:10"),
            ("export default { x: 1 };", "a.ts:0:15"),
            ("const x = 1;\nexport { x as default };", "a.ts:0:6"),
        ] {
            assert_definition(&[main, ("a.ts", module)], expected);
        }
    }

    #[test]
    fn test_re_exports() {
        let main = ("src/main.ts", "import { ^a } from '../lib';");
        let a = ("lib/a.ts", "const x = 1;\nexport { x as a, x as b };");
        for index in [
            "export { a } from './a';",
            "export { b as a } from './a';",
            "export * from './none';\nexport * from './a';",
            "import { b } from './a';\nexport { b as a };",
        ] {
            assert_definition(&[main, ("lib/index.ts", index), a], "lib/a.ts:0:6");
        }
        let index = ("lib/index.ts", "export * as a from './a';");
        assert_definition(&[main, index, a], "lib/a.ts:0:0");
    }

    #[test]
    fn test_unknown_targets() {
        let main = ("main.ts", "import { ^a } from './a';");
        assert_eq!(definition(&[main]), None);
        assert_eq!(definition(&[main, ("a.ts", "const a = 1;")]), None);
        // Modules that re-export each other
        let (a, b) = ("export * from './b';", "export * from './a';");
        assert_eq!(definition(&[main, ("a.ts", a), ("b.ts", b)]), None);
        // Not an import
        assert_eq!(definition(&[("main.ts", "const ^a = 1;")]), None);
    }

    #[test]
    fn test_tsconfig_paths_and_packages() {
        assert_definition(
            &[
                ("src/main.ts", "import { ^a } from '@/lib/a';"),
                ("src/lib/a.ts", "export const a = 1;"),
                (
                    "tsconfig.json",
                    r#"{ "compilerOptions": { "paths": { "@/*": ["./src/*"] } } }"#,
                ),
            ],
            "src/lib/a.ts:0:13",
        );
        assert_definition(
            &[
                ("src/main.ts", "import { ^a } from 'pkg';"),
                (
                    "node_modules/pkg/package.json",
                    r#"{ "types": "./index.d.ts" }"#,
                ),
                ("node_modules/pkg/index.d.ts", "export * from './a.js';"),
                ("node_modules/pkg/a.js", "exports.a = 1;"),
                ("node_modules/pkg/a.d.ts", "export declare const a: number;"),
            ],
            "node_modules/pkg/a.d.ts:0:21",
        );
    }
}
