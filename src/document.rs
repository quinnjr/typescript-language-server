use std::path::Path;

use dashmap::DashMap;
use tower_lsp::lsp_types::Url;
use tree_sitter::{InputEdit, Point, Tree};

use crate::analysis::{SymbolTable, binder};
use crate::parser::{SourceLanguage, SourceParser};

/// Represents an open document with its content and parsed tree
pub struct Document {
    pub content: String,
    pub tree: Option<Tree>,
    pub version: i32,
    pub language: SourceLanguage,
    pub symbol_table: Option<SymbolTable>,
}

impl Document {
    pub fn new(uri: &Url, content: String, version: i32, parser: &mut SourceParser) -> Self {
        let language = SourceLanguage::from_uri(uri);
        parser.set_language(language);
        let tree = parser.parse(&content, None);

        // Bind the document to create the symbol table
        let symbol_table = tree.as_ref().map(|t| binder::bind_document(t, &content));

        Self {
            content,
            tree,
            version,
            language,
            symbol_table,
        }
    }

    /// Apply incremental changes to the document
    pub fn apply_changes(
        &mut self,
        changes: Vec<tower_lsp::lsp_types::TextDocumentContentChangeEvent>,
        new_version: i32,
        parser: &mut SourceParser,
    ) {
        for change in changes {
            if let Some(range) = change.range {
                // Incremental update
                let start_byte = self.offset_at_position(range.start);
                let old_end_byte = self.offset_at_position(range.end).max(start_byte);
                let new_end_byte = start_byte + change.text.len();
                let start_position = self.point_at_offset(start_byte);
                let old_end_position = self.point_at_offset(old_end_byte);

                self.content
                    .replace_range(start_byte..old_end_byte, &change.text);

                // tree-sitter reuses nodes from the old tree, so it must know what moved
                let new_end_position = self.point_at_offset(new_end_byte);
                if let Some(tree) = self.tree.as_mut() {
                    tree.edit(&InputEdit {
                        start_byte,
                        old_end_byte,
                        new_end_byte,
                        start_position,
                        old_end_position,
                        new_end_position,
                    });
                }
            } else {
                // Full document replacement: nothing in the old tree can be reused
                self.content = change.text;
                self.tree = None;
            }
        }

        self.version = new_version;
        // Ensure parser is set to correct language before re-parsing
        parser.set_language(self.language);
        // Re-parse with old tree for incremental parsing
        self.tree = parser.parse(&self.content, self.tree.as_ref());

        // Re-bind the document
        self.symbol_table = self
            .tree
            .as_ref()
            .map(|t| binder::bind_document(t, &self.content));
    }

    /// Convert LSP position (UTF-16 column) to byte offset, clamped to the end of
    /// the line and of the document
    fn offset_at_position(&self, position: tower_lsp::lsp_types::Position) -> usize {
        let line_start: usize = self
            .content
            .split_inclusive('\n')
            .take(position.line as usize)
            .map(str::len)
            .sum();
        let line = self.content[line_start..].lines().next().unwrap_or("");

        let mut column = 0;
        for (i, ch) in line.char_indices() {
            if column >= position.character as usize {
                return line_start + i;
            }
            column += ch.len_utf16();
        }
        line_start + line.len()
    }

    /// Convert byte offset to a tree-sitter point (row and byte column)
    fn point_at_offset(&self, offset: usize) -> Point {
        let before = &self.content[..offset];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        Point::new(before.matches('\n').count(), offset - line_start)
    }

    /// Convert byte offset to LSP position
    #[allow(dead_code)] // Reserved for future incremental parsing
    pub fn position_at_offset(&self, offset: usize) -> tower_lsp::lsp_types::Position {
        let mut line = 0;
        let mut col = 0;
        let mut current_offset = 0;

        for ch in self.content.chars() {
            if current_offset >= offset {
                break;
            }
            if ch == '\n' {
                line += 1;
                col = 0;
            } else {
                col += 1;
            }
            current_offset += ch.len_utf8();
        }

        tower_lsp::lsp_types::Position::new(line, col)
    }
}

/// Manages all open documents
pub struct DocumentManager {
    documents: DashMap<Url, Document>,
}

impl DocumentManager {
    pub fn new() -> Self {
        Self {
            documents: DashMap::new(),
        }
    }

    /// Open a new document
    pub fn open(&self, uri: Url, content: String, version: i32, parser: &mut SourceParser) {
        let doc = Document::new(&uri, content, version, parser);
        self.documents.insert(uri, doc);
    }

    /// Update an existing document
    pub fn change(
        &self,
        uri: &Url,
        changes: Vec<tower_lsp::lsp_types::TextDocumentContentChangeEvent>,
        version: i32,
        parser: &mut SourceParser,
    ) {
        if let Some(mut doc) = self.documents.get_mut(uri) {
            doc.apply_changes(changes, version, parser);
        }
    }

    /// Close a document
    pub fn close(&self, uri: &Url) {
        self.documents.remove(uri);
    }

    /// Get a reference to a document
    pub fn get(&self, uri: &Url) -> Option<dashmap::mapref::one::Ref<'_, Url, Document>> {
        self.documents.get(uri)
    }

    /// Read a file: the open document if there is one, otherwise the file on disk
    pub fn read(&self, path: &Path) -> Option<String> {
        let open_document = self
            .documents
            .iter()
            .find(|doc| doc.key().to_file_path().is_ok_and(|p| p == path))
            .map(|doc| doc.content.clone());
        open_document.or_else(|| std::fs::read_to_string(path).ok())
    }
}

impl Default for DocumentManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{Position, Range, TextDocumentContentChangeEvent};

    fn create_test_uri(filename: &str) -> Url {
        Url::parse(&format!("file:///test/{}", filename)).unwrap()
    }

    #[test]
    fn test_document_new() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let content = "const x = 1;".to_string();

        let doc = Document::new(&uri, content.clone(), 1, &mut parser);

        assert_eq!(doc.content, content);
        assert_eq!(doc.version, 1);
        assert_eq!(doc.language, SourceLanguage::TypeScript);
        assert!(doc.tree.is_some());
        assert!(doc.symbol_table.is_some());
    }

    #[test]
    fn test_document_language_detection() {
        let mut parser = SourceParser::default();

        let uri = create_test_uri("test.tsx");
        let doc = Document::new(&uri, "".to_string(), 1, &mut parser);
        assert_eq!(doc.language, SourceLanguage::TypeScriptReact);

        let uri = create_test_uri("test.js");
        let doc = Document::new(&uri, "".to_string(), 1, &mut parser);
        assert_eq!(doc.language, SourceLanguage::JavaScript);

        let uri = create_test_uri("test.jsx");
        let doc = Document::new(&uri, "".to_string(), 1, &mut parser);
        assert_eq!(doc.language, SourceLanguage::JavaScriptReact);
    }

    #[test]
    fn test_document_apply_changes_full() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let mut doc = Document::new(&uri, "const x = 1;".to_string(), 1, &mut parser);

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "const y = 2;".to_string(),
        }];

        doc.apply_changes(changes, 2, &mut parser);

        assert_eq!(doc.content, "const y = 2;");
        assert_eq!(doc.version, 2);
        assert!(doc.tree.is_some());
    }

    #[test]
    fn test_document_apply_changes_incremental() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let mut doc = Document::new(&uri, "const x = 1;".to_string(), 1, &mut parser);

        // Change "1" to "42"
        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position {
                    line: 0,
                    character: 10,
                },
                end: Position {
                    line: 0,
                    character: 11,
                },
            }),
            range_length: Some(1),
            text: "42".to_string(),
        }];

        doc.apply_changes(changes, 2, &mut parser);

        assert_eq!(doc.content, "const x = 42;");
        assert_eq!(doc.version, 2);
    }

    #[test]
    fn test_document_offset_at_position() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let content = "line1\nline2\nline3".to_string();
        let doc = Document::new(&uri, content, 1, &mut parser);

        // Test line 0, character 0
        let offset = doc.offset_at_position(Position {
            line: 0,
            character: 0,
        });
        assert_eq!(offset, 0);

        // Test line 0, character 3
        let offset = doc.offset_at_position(Position {
            line: 0,
            character: 3,
        });
        assert_eq!(offset, 3);

        // Test line 1, character 0 (after "line1\n")
        let offset = doc.offset_at_position(Position {
            line: 1,
            character: 0,
        });
        assert_eq!(offset, 6);

        // Test line 2, character 2
        let offset = doc.offset_at_position(Position {
            line: 2,
            character: 2,
        });
        assert_eq!(offset, 14);
    }

    #[test]
    fn test_document_position_at_offset() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let content = "line1\nline2\nline3".to_string();
        let doc = Document::new(&uri, content, 1, &mut parser);

        let pos = doc.position_at_offset(0);
        assert_eq!(pos.line, 0);
        assert_eq!(pos.character, 0);

        let pos = doc.position_at_offset(3);
        assert_eq!(pos.line, 0);
        assert_eq!(pos.character, 3);

        let pos = doc.position_at_offset(6);
        assert_eq!(pos.line, 1);
        assert_eq!(pos.character, 0);

        let pos = doc.position_at_offset(14);
        assert_eq!(pos.line, 2);
        assert_eq!(pos.character, 2);
    }

    #[test]
    fn test_document_manager_new() {
        let manager = DocumentManager::new();
        let uri = create_test_uri("test.ts");
        assert!(manager.get(&uri).is_none());
    }

    #[test]
    fn test_document_manager_default() {
        let manager = DocumentManager::default();
        let uri = create_test_uri("test.ts");
        assert!(manager.get(&uri).is_none());
    }

    #[test]
    fn test_document_manager_open_and_get() {
        let manager = DocumentManager::new();
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");

        manager.open(uri.clone(), "const x = 1;".to_string(), 1, &mut parser);

        let doc = manager.get(&uri);
        assert!(doc.is_some());
        let doc = doc.unwrap();
        assert_eq!(doc.content, "const x = 1;");
        assert_eq!(doc.version, 1);
    }

    #[test]
    fn test_document_manager_change() {
        let manager = DocumentManager::new();
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");

        manager.open(uri.clone(), "const x = 1;".to_string(), 1, &mut parser);

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "const y = 2;".to_string(),
        }];

        manager.change(&uri, changes, 2, &mut parser);

        let doc = manager.get(&uri).unwrap();
        assert_eq!(doc.content, "const y = 2;");
        assert_eq!(doc.version, 2);
    }

    #[test]
    fn test_document_manager_close() {
        let manager = DocumentManager::new();
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");

        manager.open(uri.clone(), "const x = 1;".to_string(), 1, &mut parser);
        assert!(manager.get(&uri).is_some());

        manager.close(&uri);
        assert!(manager.get(&uri).is_none());
    }

    #[test]
    fn test_document_manager_read_prefers_open_document() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("a.ts");
        std::fs::write(&path, "saved").unwrap();
        let manager = DocumentManager::new();
        assert_eq!(manager.read(&path).as_deref(), Some("saved"));

        let uri = Url::from_file_path(&path).unwrap();
        let mut parser = SourceParser::default();
        manager.open(uri, "unsaved".to_string(), 1, &mut parser);
        assert_eq!(manager.read(&path).as_deref(), Some("unsaved"));
        assert!(manager.read(&dir.path().join("b.ts")).is_none());
    }

    #[test]
    fn test_document_manager_change_nonexistent() {
        let manager = DocumentManager::new();
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");

        // Should not panic
        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "const y = 2;".to_string(),
        }];

        manager.change(&uri, changes, 2, &mut parser);
    }

    #[test]
    fn test_document_with_complex_code() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let content = r#"
            interface User {
                id: number;
                name: string;
            }

            class UserService {
                private users: User[] = [];

                addUser(user: User): void {
                    this.users.push(user);
                }

                getUser(id: number): User | undefined {
                    return this.users.find(u => u.id === id);
                }
            }

            export { User, UserService };
        "#
        .to_string();

        let doc = Document::new(&uri, content, 1, &mut parser);

        assert!(doc.tree.is_some());
        assert!(doc.symbol_table.is_some());

        let tree = doc.tree.as_ref().unwrap();
        assert!(!tree.root_node().has_error());
    }

    #[test]
    fn test_document_multiline_changes() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let content = "line1\nline2\nline3".to_string();
        let mut doc = Document::new(&uri, content, 1, &mut parser);

        // Replace "line2" with "replaced"
        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(Range {
                start: Position {
                    line: 1,
                    character: 0,
                },
                end: Position {
                    line: 1,
                    character: 5,
                },
            }),
            range_length: Some(5),
            text: "replaced".to_string(),
        }];

        doc.apply_changes(changes, 2, &mut parser);

        assert_eq!(doc.content, "line1\nreplaced\nline3");
    }

    type Edit<'a> = ((u32, u32), (u32, u32), &'a str);

    fn collect_nodes(node: tree_sitter::Node, out: &mut Vec<(String, tree_sitter::Range)>) {
        out.push((node.kind().to_string(), node.range()));
        for child in node.children(&mut node.walk()) {
            collect_nodes(child, out);
        }
    }

    fn assert_same_as_fresh_parse(doc: &Document, parser: &mut SourceParser) {
        let fresh = Document::new(&create_test_uri("test.ts"), doc.content.clone(), 1, parser);
        let (mut edited_nodes, mut fresh_nodes) = (Vec::new(), Vec::new());
        collect_nodes(doc.tree.as_ref().unwrap().root_node(), &mut edited_nodes);
        collect_nodes(fresh.tree.as_ref().unwrap().root_node(), &mut fresh_nodes);
        assert_eq!(edited_nodes, fresh_nodes);
    }

    /// Send all edits in one notification, then check the content and the tree
    fn assert_edits(before: &str, edits: &[Edit], after: &str) {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let mut doc = Document::new(&uri, before.to_string(), 1, &mut parser);

        let changes = edits
            .iter()
            .map(|(start, end, text)| TextDocumentContentChangeEvent {
                range: Some(Range::new(
                    Position::new(start.0, start.1),
                    Position::new(end.0, end.1),
                )),
                range_length: None,
                text: text.to_string(),
            })
            .collect();
        doc.apply_changes(changes, 2, &mut parser);
        assert_eq!(doc.content, after);

        assert_same_as_fresh_parse(&doc, &mut parser);
    }

    #[test]
    fn test_edit_shifts_following_nodes() {
        assert_edits(
            "const a = 1;\nconst b = 2;\n",
            &[((0, 0), (0, 0), "function f() {}\n")],
            "function f() {}\nconst a = 1;\nconst b = 2;\n",
        );
        assert_edits(
            "const a = 1;\nconst b = 2;\nconst c = 3;\n",
            &[((0, 0), (2, 0), "")],
            "const c = 3;\n",
        );
    }

    #[test]
    fn test_edit_crlf_document() {
        assert_edits(
            "const a = 1;\r\nconst b = 2;\r\nconst c = 3;\r\n",
            &[((2, 6), (2, 7), "renamed")],
            "const a = 1;\r\nconst b = 2;\r\nconst renamed = 3;\r\n",
        );
    }

    #[test]
    fn test_edit_after_non_ascii_text() {
        for text in ["é", "สวัสดี", "😀"] {
            let quote = 11 + text.encode_utf16().count() as u32;
            assert_edits(
                &format!("const s = '{text}'; const x = 1;\n"),
                &[
                    // Insert directly after the text, then rename x on the same line
                    ((0, quote), (0, quote), "!"),
                    ((0, quote + 10), (0, quote + 11), "y"),
                ],
                &format!("const s = '{text}!'; const y = 1;\n"),
            );
        }
    }

    #[test]
    fn test_edit_multiple_changes_in_one_notification() {
        assert_edits(
            "const a = 1;\nconst b = 2;\n",
            &[
                ((0, 0), (0, 0), "let z;\n"),
                ((2, 6), (2, 7), "bb"),
                ((1, 0), (2, 0), ""),
            ],
            "let z;\nconst bb = 2;\n",
        );
    }

    #[test]
    fn test_edit_position_out_of_range_is_clamped() {
        // Past the end of a line: stays before the line ending
        assert_edits(
            "let a;\r\nlet b;",
            &[((0, 99), (0, 99), " //")],
            "let a; //\r\nlet b;",
        );
        // Past the end of the document
        assert_edits("let a;", &[((9, 9), (9, 9), "\nlet b;")], "let a;\nlet b;");
    }

    #[test]
    fn test_full_replacement_after_ranged_edit() {
        let mut parser = SourceParser::default();
        let uri = create_test_uri("test.ts");
        let mut doc = Document::new(&uri, "const a = 1;".to_string(), 1, &mut parser);
        let change = |range, text: &str| TextDocumentContentChangeEvent {
            range,
            range_length: None,
            text: text.to_string(),
        };
        let start = Range::new(Position::new(0, 0), Position::new(0, 0));

        doc.apply_changes(
            vec![
                change(Some(start), "// c\n"),
                change(None, "function f() {}"),
                change(Some(start), "let z;\n"),
            ],
            2,
            &mut parser,
        );

        assert_eq!(doc.content, "let z;\nfunction f() {}");
        assert_same_as_fresh_parse(&doc, &mut parser);
    }
}
