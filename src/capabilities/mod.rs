pub mod code_actions;
pub mod completions;
pub mod definition;
pub mod diagnostics;
pub mod folding;
pub mod hover;
pub mod import_definition;
pub mod inlay_hints;
pub mod references;
pub mod rename;
pub mod selection_range;
pub mod semantic_tokens;
pub mod signature_help;
pub mod symbols;
pub mod type_diagnostics;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::binder::bind_document;
    use crate::parser::SourceParser;
    use crate::position::utf16_len;
    use std::fmt::Write;
    use tower_lsp::lsp_types::*;

    /// Call every capability at the given cursor positions and list the positions they return
    fn all_positions(source: &str, cursors: &[Position]) -> String {
        let tree = SourceParser::default().parse(source, None).unwrap();
        let table = bind_document(&tree, source);
        let uri = Url::parse("file:///test.ts").unwrap();
        let whole = Range::new(Position::new(0, 0), Position::new(99, 0));
        let mut out = String::new();

        let diagnostics = diagnostics::get_syntax_diagnostics(&tree, source);
        assert!(!diagnostics.is_empty());
        for diagnostic in diagnostics {
            writeln!(out, "{:?}", diagnostic.range).unwrap();
        }
        let types = type_diagnostics::get_type_diagnostics(&tree, source, &table);
        let mut types: Vec<_> = types.iter().map(|d| format!("{:?}", d.range)).collect();
        types.sort();
        writeln!(out, "{types:?}").unwrap();
        writeln!(out, "{:?}", symbols::get_document_symbols(&tree, source)).unwrap();
        writeln!(
            out,
            "{:?}",
            semantic_tokens::get_semantic_tokens(&tree, source)
        )
        .unwrap();
        writeln!(out, "{:?}", folding::get_folding_ranges(&tree, source)).unwrap();
        let hints = inlay_hints::get_inlay_hints(&tree, source, &table, whole);
        assert!(!hints.is_empty());
        writeln!(out, "{hints:?}").unwrap();

        for &at in cursors {
            writeln!(out, "at {at:?}").unwrap();
            let hover = hover::get_hover(&tree, source, at);
            writeln!(out, "{:?}", hover.map(|h| h.range)).unwrap();
            let selection = super::selection_range::get_selection_ranges(&tree, source, &[at]);
            writeln!(out, "{selection:?}").unwrap();
            let definition = definition::get_definition(&table, source, at, &uri);
            writeln!(out, "{definition:?}").unwrap();
            let references = references::get_references(&table, source, at, &uri, true);
            writeln!(out, "{references:?}").unwrap();
            let prepared = rename::prepare_rename(&table, source, at);
            writeln!(out, "{prepared:?}").unwrap();
            let edit = rename::rename_symbol(&tree, source, &table, at, "n", &uri);
            writeln!(out, "{edit:?}").unwrap();
            let help = signature_help::get_signature_help(&tree, source, &table, at);
            writeln!(out, "{:?}", help.map(|h| h.active_parameter)).unwrap();

            let params = CompletionParams {
                text_document_position: TextDocumentPositionParams::new(
                    TextDocumentIdentifier::new(uri.clone()),
                    at,
                ),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            };
            let items = completions::get_completions(&tree, source, &table, &params);
            writeln!(out, "{}", items.len()).unwrap();

            // From the cursor to the end of the line, for a reassigned constant
            let end = Position::new(at.line, line_length(source, at.line));
            let mut diagnostic = Diagnostic::new_simple(Range::new(at, end), String::new());
            diagnostic.code = Some(NumberOrString::Number(2588));
            diagnostic.source = Some("typescript".to_string());
            let range = diagnostic.range;
            let actions =
                code_actions::get_code_actions(&uri, range, &[diagnostic], &table, source);
            for action in actions {
                if let CodeActionOrCommand::CodeAction(action) = action {
                    let changes = action.edit.and_then(|e| e.changes).unwrap_or_default();
                    let ranges: Vec<_> = changes.values().flatten().map(|e| e.range).collect();
                    writeln!(out, "{} {ranges:?}", action.title).unwrap();
                }
            }
        }
        out
    }

    fn line_length(source: &str, line: u32) -> u32 {
        utf16_len(source.lines().nth(line as usize).unwrap())
    }

    #[test]
    fn test_positions_count_utf16_units() {
        let source = "\
/* éส😀 */ function f(a: number, b) { return a + b; }
/* éส😀 */ const obj = { x: 1 }; f(1, obj.x); obj.
/* éส😀 */ interface T { t: T } let v: T; v = f('éส😀', 2);
/* éส😀 */ class C {
  m() { /* 😀 */ return [ /* é */ v,
  ]; } }
/* éส😀 */ const k = 1; const s = { k }; k = 2; let = ;
";
        // The same UTF-16 length in ASCII must give the same positions everywhere
        let ascii = source.replace(['é', 'ส'], "a").replace('😀', "aa");
        let mut cursors = Vec::new();
        for (line, text) in source.lines().enumerate() {
            for (offset, _) in text.char_indices().chain([(text.len(), ' ')]) {
                cursors.push(Position::new(line as u32, utf16_len(&text[..offset])));
            }
        }
        let actual = all_positions(source, &cursors);
        let expected = all_positions(&ascii, &cursors);
        for (actual, expected) in actual.lines().zip(expected.lines()) {
            assert_eq!(actual, expected);
        }
        assert_eq!(actual.len(), expected.len());
    }
}
