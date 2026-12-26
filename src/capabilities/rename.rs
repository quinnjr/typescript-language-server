use std::collections::HashMap;

use tower_lsp::lsp_types::{Position, Range, TextEdit, Url, WorkspaceEdit};
use tree_sitter::Tree;

use crate::analysis::{Symbol, SymbolTable};
use crate::position::{byte_column, point_at};

/// Prepare rename - check if renaming is valid at this position
pub fn prepare_rename(
    symbol_table: &SymbolTable,
    source: &str,
    position: Position,
) -> Option<Range> {
    // Return the range of the identifier being renamed
    find_symbol(symbol_table, source, position).map(|(_, range)| range)
}

/// Rename the symbol at the given position
pub fn rename_symbol(
    tree: &Tree,
    source: &str,
    symbol_table: &SymbolTable,
    position: Position,
    new_name: &str,
    uri: &Url,
) -> Option<WorkspaceEdit> {
    let (symbol, _) = find_symbol(symbol_table, source, position)?;

    // Edit the declaration and all references
    let edits = symbol_ranges(symbol)
        .map(|range| TextEdit {
            range,
            new_text: replacement_text(tree, source, range, &symbol.name, new_name),
        })
        .collect();

    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);

    Some(WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    })
}

/// Find the symbol at a position and the range of the identifier there.
/// There is no lookup by name: `x` in `obj.x` must not rename a variable `x`
fn find_symbol<'a>(
    symbol_table: &'a SymbolTable,
    source: &str,
    position: Position,
) -> Option<(&'a Symbol, Range)> {
    let identifier = find_identifier_at_position(source, position)?;
    let symbol = symbol_table.get_symbol(symbol_table.symbol_at_position(position)?)?;
    let range = symbol_ranges(symbol).find(|r| r.start <= position && position <= r.end)?;
    (symbol.name == identifier).then_some((symbol, range))
}

fn symbol_ranges(symbol: &Symbol) -> impl Iterator<Item = Range> {
    std::iter::once(symbol.name_range).chain(symbol.references.iter().copied())
}

/// Text for one renamed place. Where the name also names a property, import or export,
/// keep that name: `{ a }` becomes `{ a: b }`
fn replacement_text(
    tree: &Tree,
    source: &str,
    range: Range,
    old_name: &str,
    new_name: &str,
) -> String {
    let node = tree
        .root_node()
        .descendant_for_point_range(point_at(source, range.start), point_at(source, range.end));
    let parent = node.and_then(|n| n.parent());
    let has_alias = parent.is_some_and(|p| p.child_by_field_name("alias").is_some());

    match (node.map(|n| n.kind()), parent.map(|p| p.kind())) {
        (Some("shorthand_property_identifier" | "shorthand_property_identifier_pattern"), _) => {
            format!("{old_name}: {new_name}")
        }
        (_, Some("import_specifier")) if !has_alias => format!("{old_name} as {new_name}"),
        (_, Some("export_specifier")) if !has_alias => format!("{new_name} as {old_name}"),
        _ => new_name.to_string(),
    }
}

fn find_identifier_at_position(source: &str, position: Position) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();
    let line_idx = position.line as usize;

    if line_idx >= lines.len() {
        return None;
    }

    let line = lines[line_idx];
    // Index into the characters of the line
    let col = line[..byte_column(line, position.character)]
        .chars()
        .count();

    let chars: Vec<char> = line.chars().collect();

    let mut start = col;
    while start > 0 && is_identifier_char(chars.get(start - 1).copied()) {
        start -= 1;
    }

    let mut end = col;
    while end < chars.len() && is_identifier_char(chars.get(end).copied()) {
        end += 1;
    }

    if start == end {
        return None;
    }

    let identifier: String = chars[start..end].iter().collect();

    if is_valid_identifier(&identifier) {
        Some(identifier)
    } else {
        None
    }
}

fn is_identifier_char(c: Option<char>) -> bool {
    match c {
        Some(c) => c.is_alphanumeric() || c == '_' || c == '$',
        None => false,
    }
}

fn is_valid_identifier(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }

    let mut chars = s.chars();
    let first = chars.next().unwrap();

    if !first.is_alphabetic() && first != '_' && first != '$' {
        return false;
    }

    chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::SymbolFlags;
    use crate::analysis::binder::bind_document;
    use crate::parser::SourceParser;

    fn create_test_uri() -> Url {
        Url::parse("file:///test/test.ts").unwrap()
    }

    fn parse(source: &str) -> Tree {
        SourceParser::default().parse(source, None).unwrap()
    }

    /// Rename the identifier after the `^` marker to `NEW` and compare the whole text.
    /// Without an expected text, the rename must be refused
    fn assert_rename(marked: &str, expected: Option<&str>) {
        let line = marked.lines().position(|l| l.contains('^')).unwrap();
        let column = marked.lines().nth(line).unwrap().find('^').unwrap();
        let position = Position::new(line as u32, column as u32);
        let source = marked.replacen('^', "", 1);
        let tree = parse(&source);
        let table = bind_document(&tree, &source);

        let prepared = prepare_rename(&table, &source, position);
        assert_eq!(prepared.map(|r| r.start), expected.map(|_| position));

        let edit = rename_symbol(&tree, &source, &table, position, "NEW", &create_test_uri());
        let actual = edit.map(|edit| {
            let mut edits = edit.changes.unwrap().remove(&create_test_uri()).unwrap();
            edits.sort_by_key(|e| std::cmp::Reverse((e.range.start.line, e.range.start.character)));
            let mut lines: Vec<String> = source.lines().map(String::from).collect();
            for TextEdit { range, new_text } in edits {
                let columns = range.start.character as usize..range.end.character as usize;
                lines[range.start.line as usize].replace_range(columns, &new_text);
            }
            lines.join("\n")
        });
        assert_eq!(actual.as_deref(), expected);
    }

    #[test]
    fn test_rename_keeps_shorthand_property_names() {
        assert_rename(
            "const ^k = 1;\nconst o = { k, j: k };",
            Some("const NEW = 1;\nconst o = { k: NEW, j: NEW };"),
        );
        assert_rename(
            "const { a, b = a } = o;\nf(^a);",
            Some("const { a: NEW, b = NEW } = o;\nf(NEW);"),
        );
        assert_rename(
            "function f({ a = 1 }) { return { ^a }; }",
            Some("function f({ a: NEW = 1 }) { return { a: NEW }; }"),
        );
        assert_rename(
            "let ^a, b;\n({ a, b } = o);\n({ a = 1 } = o);",
            Some("let NEW, b;\n({ a: NEW, b } = o);\n({ a: NEW = 1 } = o);"),
        );
    }

    #[test]
    fn test_rename_keeps_import_and_export_names() {
        assert_rename(
            "import { ^a, b as c } from './m';\na;\nexport { a };",
            Some("import { a as NEW, b as c } from './m';\nNEW;\nexport { NEW as a };"),
        );
        assert_rename(
            "import { b as ^c } from './m';\nexport { c as d };\nexport default c;",
            Some("import { b as NEW } from './m';\nexport { NEW as d };\nexport default NEW;"),
        );
        assert_rename(
            "import type { ^T } from './m';\nlet v: T;",
            Some("import type { T as NEW } from './m';\nlet v: NEW;"),
        );
    }

    #[test]
    fn test_rename_refuses_unknown_names() {
        assert_rename("const x = 1;\nobj.^x;", None);
        assert_rename("const x = 1;\nconst o = { ^x: 1 };", None);
    }

    #[test]
    fn test_signature_parameters_are_not_references() {
        assert_rename(
            "const ^a = 1;\ntype F = ({ a }: X, [b]: typeof a) => void;",
            Some("const NEW = 1;\ntype F = ({ a }: X, [b]: typeof NEW) => void;"),
        );
    }

    #[test]
    fn test_is_identifier_char() {
        assert!(is_identifier_char(Some('a')));
        assert!(is_identifier_char(Some('Z')));
        assert!(is_identifier_char(Some('0')));
        assert!(is_identifier_char(Some('_')));
        assert!(is_identifier_char(Some('$')));
        assert!(!is_identifier_char(Some(' ')));
        assert!(!is_identifier_char(Some('.')));
        assert!(!is_identifier_char(None));
    }

    #[test]
    fn test_is_valid_identifier() {
        assert!(is_valid_identifier("x"));
        assert!(is_valid_identifier("myVar"));
        assert!(is_valid_identifier("_private"));
        assert!(is_valid_identifier("$jquery"));
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier("123abc"));
    }

    #[test]
    fn test_find_identifier_at_position() {
        let source = "const myVar = 42;";
        let result = find_identifier_at_position(source, Position::new(0, 8));
        assert_eq!(result, Some("myVar".to_string()));
    }

    #[test]
    fn test_find_identifier_out_of_bounds() {
        let source = "const x = 42;";
        let result = find_identifier_at_position(source, Position::new(10, 0));
        assert!(result.is_none());
    }

    #[test]
    fn test_find_identifier_column_out_of_bounds() {
        let source = "const x = 42;";
        let result = find_identifier_at_position(source, Position::new(0, 100));
        assert!(result.is_none());
    }

    #[test]
    fn test_prepare_rename() {
        let mut table = SymbolTable::new();
        let source = "const x = 1;";

        let range = Range {
            start: Position::new(0, 6),
            end: Position::new(0, 7),
        };

        table.create_symbol("x".to_string(), SymbolFlags::VARIABLE, range, range, 0);

        let result = prepare_rename(&table, source, Position::new(0, 6));
        assert!(result.is_some());
        assert_eq!(result.unwrap(), range);
    }

    #[test]
    fn test_prepare_rename_not_found() {
        let table = SymbolTable::new();
        let source = "const x = unknownVar;";

        let result = prepare_rename(&table, source, Position::new(0, 15));
        assert!(result.is_none());
    }

    #[test]
    fn test_rename_symbol() {
        let mut table = SymbolTable::new();
        let uri = create_test_uri();
        let source = "const x = 1;";

        let range = Range {
            start: Position::new(0, 6),
            end: Position::new(0, 7),
        };

        table.create_symbol("x".to_string(), SymbolFlags::VARIABLE, range, range, 0);

        let tree = parse(source);
        let result = rename_symbol(&tree, source, &table, Position::new(0, 6), "y", &uri);
        assert!(result.is_some());

        let edit = result.unwrap();
        assert!(edit.changes.is_some());

        let changes = edit.changes.unwrap();
        let file_edits = changes.get(&uri).unwrap();
        assert_eq!(file_edits.len(), 1);
        assert_eq!(file_edits[0].new_text, "y");
    }

    #[test]
    fn test_rename_symbol_with_references() {
        let mut table = SymbolTable::new();
        let uri = create_test_uri();
        let source = "const x = 1;";

        let decl_range = Range {
            start: Position::new(0, 6),
            end: Position::new(0, 7),
        };

        let id = table.create_symbol(
            "x".to_string(),
            SymbolFlags::VARIABLE,
            decl_range,
            decl_range,
            0,
        );

        // Add a reference
        let ref_range = Range {
            start: Position::new(1, 0),
            end: Position::new(1, 1),
        };
        table.add_reference(id, ref_range);

        let tree = parse(source);
        let result = rename_symbol(&tree, source, &table, Position::new(0, 6), "newName", &uri);
        assert!(result.is_some());

        let edit = result.unwrap();
        let changes = edit.changes.unwrap();
        let file_edits = changes.get(&uri).unwrap();

        // Should have declaration + 1 reference
        assert_eq!(file_edits.len(), 2);
    }

    #[test]
    fn test_rename_symbol_not_found() {
        let table = SymbolTable::new();
        let uri = create_test_uri();
        let source = "const x = unknownVar;";

        let tree = parse(source);
        let result = rename_symbol(&tree, source, &table, Position::new(0, 15), "newName", &uri);
        assert!(result.is_none());
    }
}
