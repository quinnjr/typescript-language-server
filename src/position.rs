//! Conversion between LSP positions, whose columns count UTF-16 units, and
//! tree-sitter points, whose columns count bytes.
//!
//! Every `Position` in this crate is an LSP position. Create them from nodes with
//! [`Utf16Columns`], and never index a string with `Position::character`.

use std::collections::HashMap;

use tower_lsp::lsp_types::{Position, Range};
use tree_sitter::{Node, Point};

/// Converts tree-sitter points to LSP positions. Built once per document, so that
/// converting many nodes on one long line stays fast
pub struct Utf16Columns {
    /// For rows with non-ASCII text: the byte column after each such character, and
    /// how many more bytes than UTF-16 units the row has up to there
    rows: HashMap<usize, Vec<(usize, usize)>>,
}

impl Utf16Columns {
    pub fn new(source: &str) -> Self {
        let mut rows = HashMap::new();
        if !source.is_ascii() {
            for (row, line) in source.split('\n').enumerate() {
                let mut surplus = 0;
                let wide_chars: Vec<_> = line
                    .char_indices()
                    .filter(|(_, ch)| !ch.is_ascii())
                    .map(|(start, ch)| {
                        surplus += ch.len_utf8() - ch.len_utf16();
                        (start + ch.len_utf8(), surplus)
                    })
                    .collect();
                if !wide_chars.is_empty() {
                    rows.insert(row, wide_chars);
                }
            }
        }
        Self { rows }
    }

    pub fn position(&self, point: Point) -> Position {
        let surplus = self.rows.get(&point.row).map_or(0, |wide_chars| {
            let before = wide_chars.partition_point(|(end, _)| *end <= point.column);
            before.checked_sub(1).map_or(0, |i| wide_chars[i].1)
        });
        Position::new(point.row as u32, (point.column - surplus) as u32)
    }

    pub fn range(&self, node: &Node) -> Range {
        Range::new(
            self.position(node.start_position()),
            self.position(node.end_position()),
        )
    }
}

/// Convert an LSP position to a tree-sitter point, clamped to the end of the line
pub fn point_at(source: &str, position: Position) -> Point {
    let row = position.line as usize;
    let line = source.lines().nth(row).unwrap_or("");
    Point::new(row, byte_column(line, position.character))
}

/// Byte offset of an LSP column in a line, clamped to the end of the line
pub fn byte_column(line: &str, character: u32) -> usize {
    let mut column = 0;
    for (offset, ch) in line.char_indices() {
        if column >= character as usize {
            return offset;
        }
        column += ch.len_utf16();
    }
    line.len()
}

/// Length of a text in LSP columns
pub fn utf16_len(text: &str) -> u32 {
    text.encode_utf16().count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_columns_convert_both_ways() {
        // Bytes per character: a = 1, é = 2, ส = 3, 😀 = 4 (two UTF-16 units)
        let source = "ascii\naéส😀b\nend";
        let columns = Utf16Columns::new(source);
        for (byte, character) in [(0, 0), (1, 1), (3, 2), (6, 3), (10, 5), (11, 6)] {
            let (point, position) = (Point::new(1, byte), Position::new(1, character));
            assert_eq!(columns.position(point), position);
            assert_eq!(point_at(source, position), point);
        }
        assert_eq!(columns.position(Point::new(2, 3)), Position::new(2, 3));
    }

    #[test]
    fn test_positions_outside_the_text_are_clamped() {
        assert_eq!(byte_column("é", 9), 2);
        // Inside the surrogate pair of an emoji: moves to a character boundary
        assert_eq!(byte_column("😀b", 1), 4);
        assert_eq!(point_at("a\r\nb", Position::new(0, 9)), Point::new(0, 1));
        assert_eq!(point_at("a", Position::new(5, 3)), Point::new(5, 0));
    }
}
