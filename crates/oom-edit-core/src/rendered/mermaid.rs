//! Bounded text diagrams remain opaque; no pixel claims an authored source byte.

use super::*;

fn picture(body: &str, width: u16) -> Result<Vec<StyledLine>, String> {
    let picture = boxmaid::render(
        body,
        &boxmaid::Options {
            width: usize::from(width),
            ascii: false,
        },
    )
    .map_err(|error| error.to_string())?;
    if picture.cells.is_empty() {
        return Err("empty diagram".into());
    }
    let mut lines = Vec::with_capacity(picture.cells.len());
    for row in picture.cells {
        let mut text = String::new();
        let mut spans: Vec<Span> = Vec::new();
        let mut column = 0;
        for (index, cell) in row
            .iter()
            .enumerate()
            .filter(|(_, cell)| !cell.is_continuation())
        {
            let reserved = 1 + row[index + 1..]
                .iter()
                .take_while(|cell| cell.is_continuation())
                .count();
            if cell.s.width() != reserved {
                return Err("diagram glyph widths do not match the editor".into());
            }
            if cell.s.chars().any(char::is_control) {
                return Err("non-text diagram output".into());
            }
            let style = match cell.role {
                boxmaid::Role::Title | boxmaid::Role::ClusterTitle | boxmaid::Role::BlockTitle => {
                    SemanticStyle::Strong
                }
                boxmaid::Role::NodeText | boxmaid::Role::EdgeLabel | boxmaid::Role::Note => {
                    SemanticStyle::CodeBlock
                }
                _ => SemanticStyle::Muted,
            };
            let end = column + cell.s.chars().count();
            if let Some(previous) = spans.last_mut().filter(|span| span.style == style) {
                previous.end_col = end;
            } else if column < end {
                spans.push(Span {
                    start_col: column,
                    end_col: end,
                    style,
                });
            }
            text.push_str(&cell.s);
            column = end;
        }
        let untrimmed_bytes = text.len();
        text.truncate(text.trim_end_matches(' ').len());
        let reserved = row.len().saturating_sub(untrimmed_bytes - text.len());
        if text.width() != reserved {
            return Err("diagram glyph widths do not match the editor".into());
        }
        let end = text.chars().count();
        spans.retain(|span| span.start_col < end);
        for span in &mut spans {
            span.end_col = span.end_col.min(end);
        }
        if text.width() > usize::from(width) {
            return Err("diagram does not fit; widen the pane".into());
        }
        lines.push(StyledLine { text, spans });
    }
    Ok(lines)
}

impl RenderedLayoutBuilder<'_> {
    pub(super) fn render_mermaid(&mut self, body: &str, source: &Range<usize>) {
        let first = self.lines.len();
        let text = self.highlighter.text();
        let start = text[..source.start].rfind('\n').map_or(0, |at| at + 1);
        let end = source.end
            + usize::from(
                text.as_bytes().get(source.end) == Some(&b'\n')
                    && text.as_bytes().get(source.end.saturating_sub(1)) != Some(&b'\n'),
            );
        let fence_source = start..end;
        let opaque = match picture(body, self.width) {
            Ok(lines) => {
                for line in lines {
                    self.make_generated_content_line(line, fence_source.clone());
                }
                true
            }
            Err(error) => {
                self.make_generated_content_line(
                    StyledLine {
                        text: format!("Mermaid: {error}"),
                        spans: Vec::new(),
                    },
                    fence_source.clone(),
                );
                let mut offset = source.start;
                // Literal fallback owns its actual bytes, including fence delimiters.
                let raw = self.highlighter.text()[source.clone()].to_owned();
                for line in raw.split_inclusive('\n') {
                    let end = offset + line.len();
                    let visible = line.trim_end_matches(['\r', '\n']);
                    let styled = StyledLine {
                        text: visible.to_owned(),
                        spans: vec![Span {
                            start_col: 0,
                            end_col: visible.chars().count(),
                            style: SemanticStyle::CodeBlock,
                        }],
                    };
                    self.make_content_line(mapped_code_from_styled(styled, offset), offset..end);
                    offset = end;
                }
                false
            }
        };
        for line in &mut self.lines[first..] {
            line.role = RenderedLineRole::CodeFence;
        }
        self.code_fence_regions.push(RenderedCodeFenceRegion {
            rows: first..self.lines.len(),
            source: fence_source,
            opaque,
        });
    }
}
