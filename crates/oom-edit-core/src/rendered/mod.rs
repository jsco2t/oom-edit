//! rendered layout renderer — produces styled, wrapped, source-mapped rendered lines.
//!
//! `RenderedLayout::build(&BlockModel, width, &Highlighter)` implements every VW
//! row (VW-1..VW-14) from plan §6.3.2, plus the front-matter panel (FR-3.6).
//!
//! See architecture §6.4 for the pipeline description.
//!
//! ## Inline styling rule
//!
//! When mapping `Inline` nodes to `SemanticStyle` spans, nested emphasis
//! resolves to the innermost semantic. For example, `Strong(Emph(..))`
//! resolves to `Strong` — the core does not compose modifier stacks.
//! Real modifier composition happens theme-side in the TUI. This rule is
//! documented here so implementers know the core's behavior is intentionally
//! flat: each inline node carries exactly one `SemanticStyle`.

mod blocks;
mod mermaid;
pub mod nav;
mod retained;
mod rows;
mod table;
mod wrap;

use std::ops::Range;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::style::{
    JumpTarget, LineKind, RenderedLayout, RenderedLine, RenderedLineRole, SemanticStyle, Span,
    StyledLine, TargetKind,
};
use crate::syntax;
use wrap::{wrap_mapped_line, MappedLine};

/// Private source provenance for one complete rendered fenced-code surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedCodeFenceRegion {
    pub(crate) rows: Range<usize>,
    pub(crate) source: Range<usize>,
    pub(crate) opaque: bool,
}

// ── Public API ─────────────────────────────────────────────────────────────

impl RenderedLayout {
    /// Build a `RenderedLayout` from a `BlockModel`, layout width, and highlighter.
    ///
    /// Produces styled, wrapped, source-mapped rendered lines implementing
    /// every VW row (VW-1..VW-14) and the front-matter panel (FR-3.6).
    ///
    /// Blank-line policy: exactly one synthetic blank line between top-level
    /// blocks; no leading blank before the first line; no trailing blank after
    /// the last.
    #[cfg(test)]
    pub(crate) fn build(model: &BlockModel, width: u16, highlighter: &syntax::Highlighter) -> Self {
        Self::build_with_fence_regions(model, width, highlighter, false).0
    }

    /// Build a layout and its private fenced-code provenance companion.
    #[cfg(test)]
    pub(crate) fn build_with_fence_regions(
        model: &BlockModel,
        width: u16,
        highlighter: &syntax::Highlighter,
        front_matter_collapsed: bool,
    ) -> (Self, Vec<RenderedCodeFenceRegion>) {
        if width == 0 {
            return (Self::default(), Vec::new());
        }

        let layout = RenderedLayoutBuilder::new(model, width, highlighter, front_matter_collapsed);
        layout.build()
    }

    /// Build once and record the exact rows and metadata emitted by each
    /// top-level semantic block, footnotes, and the link appendix.
    pub(crate) fn build_with_boundaries(
        model: &BlockModel,
        width: u16,
        highlighter: &syntax::Highlighter,
        front_matter_collapsed: bool,
    ) -> (Self, Vec<RenderedCodeFenceRegion>, Vec<LayoutBoundary>) {
        if width == 0 {
            return (Self::default(), Vec::new(), Vec::new());
        }
        RenderedLayoutBuilder::new(model, width, highlighter, front_matter_collapsed)
            .build_with_boundaries()
    }
}

// ── Builder ────────────────────────────────────────────────────────────────

struct RenderedLayoutBuilder<'a> {
    model: &'a BlockModel,
    width: u16,
    highlighter: &'a syntax::Highlighter,
    lines: Vec<RenderedLine>,
    jump_targets: Vec<JumpTarget>,
    link_index: Vec<(usize, String)>,
    last_content_source: Option<Range<usize>>,
    next_link_marker: usize,
    footnote_defs: Vec<FootnoteDef>,
    front_matter_collapsed: bool,
    code_fence_regions: Vec<RenderedCodeFenceRegion>,
}

/// Half-open output ranges owned by one top-level block or by the appendices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayoutBoundary {
    pub rows: Range<usize>,
    pub targets: Range<usize>,
    pub links: Range<usize>,
    pub fences: Range<usize>,
}

/// One independently rendered block using the canonical builder.
pub(crate) struct BlockRows {
    pub(crate) lines: Vec<RenderedLine>,
    pub(crate) jump_targets: Vec<JumpTarget>,
    pub(crate) link_index: Vec<(usize, String)>,
    pub(crate) code_fence_regions: Vec<RenderedCodeFenceRegion>,
}

pub(crate) fn render_block_chunk(
    model: &BlockModel,
    index: usize,
    width: u16,
    highlighter: &syntax::Highlighter,
    preceding_source: Option<Range<usize>>,
    has_previous_rows: bool,
    first_link_marker: usize,
) -> BlockRows {
    let mut builder = RenderedLayoutBuilder::new(model, width, highlighter, false);
    builder.last_content_source = preceding_source;
    builder.next_link_marker = first_link_marker;
    let block = &model.blocks[index];
    if has_previous_rows {
        builder.add_separator_before(block.span.clone());
    }
    builder.render_block(block);
    for target in &mut builder.jump_targets {
        if let TargetKind::Link(index) = &mut target.kind {
            *index += first_link_marker;
        }
    }
    BlockRows {
        lines: builder.lines,
        jump_targets: builder.jump_targets,
        link_index: builder.link_index,
        code_fence_regions: builder.code_fence_regions,
    }
}

#[derive(Debug, Default)]
struct MappedInlineLines<'a> {
    lines: Vec<MappedLine<'a>>,
    breaks: Vec<Range<usize>>,
}

impl<'a> MappedInlineLines<'a> {
    fn one(line: MappedLine<'a>) -> Self {
        Self {
            lines: vec![line],
            breaks: Vec::new(),
        }
    }

    fn line_break(source: Range<usize>) -> Self {
        Self {
            lines: vec![MappedLine::default(), MappedLine::default()],
            breaks: vec![source],
        }
    }

    fn append(&mut self, mut other: Self) {
        if self.lines.is_empty() {
            *self = other;
            return;
        }
        if let Some(first) = other.lines.first_mut() {
            self.lines
                .last_mut()
                .expect("non-empty inline composition")
                .append(std::mem::take(first));
        }
        self.lines.extend(other.lines.into_iter().skip(1));
        self.breaks.append(&mut other.breaks);
    }

    fn push_generated_at_start(&mut self, text: &str, style: SemanticStyle) {
        if let Some(first) = self.lines.first_mut() {
            first.prepend_generated(text, style);
        }
    }

    fn push_generated_at_end(&mut self, text: &str, style: SemanticStyle) {
        if let Some(last) = self.lines.last_mut() {
            last.push_generated(text, style);
        }
    }
}

impl<'a> RenderedLayoutBuilder<'a> {
    fn new(
        model: &'a BlockModel,
        width: u16,
        highlighter: &'a syntax::Highlighter,
        front_matter_collapsed: bool,
    ) -> Self {
        Self {
            model,
            width,
            highlighter,
            lines: Vec::new(),
            jump_targets: Vec::new(),
            link_index: Vec::new(),
            last_content_source: None,
            next_link_marker: 0,
            footnote_defs: Vec::new(),
            front_matter_collapsed,
            code_fence_regions: Vec::new(),
        }
    }

    #[cfg(test)]
    fn build(self) -> (RenderedLayout, Vec<RenderedCodeFenceRegion>) {
        let (layout, fences, _) = self.build_with_boundaries();
        (layout, fences)
    }

    fn build_with_boundaries(
        mut self,
    ) -> (
        RenderedLayout,
        Vec<RenderedCodeFenceRegion>,
        Vec<LayoutBoundary>,
    ) {
        let mut boundaries = Vec::with_capacity(self.model.blocks.len() + 2);
        // Process top-level blocks
        for (i, block) in self.model.blocks.iter().enumerate() {
            let before = self.boundary_start();
            if i > 0 && !self.lines.is_empty() {
                self.add_separator_before(block.span.clone());
            }
            self.render_block(block);
            boundaries.push(self.boundary_since(before));
        }

        let appendix_start = self.boundary_start();
        // Append footnote definitions at document end
        self.append_footnotes();
        boundaries.push(self.boundary_since(appendix_start));

        let link_start = self.boundary_start();
        // Append link index at document end (if any links were found)
        if !self.link_index.is_empty() {
            self.add_synthetic_blank(Range { start: 0, end: 0 });
            self.append_link_index();
        }
        boundaries.push(self.boundary_since(link_start));

        let line_numbers = rendered_line_numbers(
            &self.lines,
            self.highlighter.text().len(),
            self.highlighter.line_starts(),
        );
        (
            RenderedLayout {
                lines: self.lines,
                line_numbers,
                jump_targets: self.jump_targets,
                link_index: self.link_index,
            },
            self.code_fence_regions,
            boundaries,
        )
    }

    fn boundary_start(&self) -> LayoutBoundary {
        LayoutBoundary {
            rows: self.lines.len()..self.lines.len(),
            targets: self.jump_targets.len()..self.jump_targets.len(),
            links: self.link_index.len()..self.link_index.len(),
            fences: self.code_fence_regions.len()..self.code_fence_regions.len(),
        }
    }

    fn boundary_since(&self, mut start: LayoutBoundary) -> LayoutBoundary {
        start.rows.end = self.lines.len();
        start.targets.end = self.jump_targets.len();
        start.links.end = self.link_index.len();
        start.fences.end = self.code_fence_regions.len();
        start
    }

    fn add_synthetic_blank(&mut self, source: Range<usize>) {
        let source = self.last_content_source.clone().unwrap_or(source);
        self.lines.push(RenderedLine {
            styled: StyledLine {
                text: String::new(),
                spans: Vec::new(),
            },
            source: source.clone(),
            kind: LineKind::Synthetic,
            role: RenderedLineRole::Document,
            atoms: Vec::new(),
        });
    }

    fn add_separator_before(&mut self, next_source: Range<usize>) {
        let source_blank = source_blank_line_before(self.highlighter.text(), next_source.start);
        if let Some(source) = source_blank {
            self.lines.push(RenderedLine {
                styled: StyledLine {
                    text: String::new(),
                    spans: Vec::new(),
                },
                source: source.clone(),
                kind: LineKind::Content,
                role: RenderedLineRole::Document,
                atoms: Vec::new(),
            });
            self.set_last_content_source(source);
        } else {
            self.add_synthetic_blank(next_source);
        }
    }

    fn set_last_content_source(&mut self, source: Range<usize>) {
        self.last_content_source = Some(source);
    }

    fn make_content_line(&mut self, mapped: MappedLine<'_>, source: Range<usize>) {
        let (styled, atoms) = mapped.into_parts();
        self.lines.push(RenderedLine {
            styled,
            source: source.clone(),
            kind: LineKind::Content,
            role: RenderedLineRole::Document,
            atoms,
        });
        self.set_last_content_source(source);
    }

    fn make_synthetic_line(&mut self, mapped: MappedLine<'_>, source: Range<usize>) {
        let source = self.last_content_source.clone().unwrap_or(source);
        let (styled, atoms) = mapped.into_parts();
        self.lines.push(RenderedLine {
            styled,
            source,
            kind: LineKind::Synthetic,
            role: RenderedLineRole::Document,
            atoms,
        });
    }

    fn make_generated_content_line(&mut self, styled: StyledLine, source: Range<usize>) {
        self.make_content_line(mapped_from_styled(styled, None), source);
    }

    fn make_source_content_line(
        &mut self,
        styled: StyledLine,
        source: Range<usize>,
        visible_start: usize,
    ) {
        self.make_content_line(mapped_from_styled(styled, Some(visible_start)), source);
    }

    fn make_synthetic_styled_line(&mut self, styled: StyledLine, source: Range<usize>) {
        self.make_synthetic_line(mapped_from_styled(styled, None), source);
    }

    fn register_link(&mut self, dest: String) -> usize {
        let marker = self.next_link_marker;
        self.next_link_marker += 1;
        self.link_index.push((marker, dest));
        marker
    }

    // ── Block renderers ──────────────────────────────────────────────

    fn render_block(&mut self, block: &Block) {
        match &block.kind {
            BlockKind::FrontMatter => self.render_front_matter(block),
            BlockKind::Heading { level, inlines } => {
                self.render_heading(*level, inlines, &block.span)
            }
            BlockKind::Paragraph { inlines } => self.render_paragraph(inlines, &block.span),
            BlockKind::CodeFence {
                lang,
                content_span,
                indented,
                diagram,
            } => {
                if let Some(body) = diagram {
                    self.render_mermaid(body, &block.span);
                } else {
                    self.render_code_fence(lang, content_span, *indented, &block.span);
                }
            }
            BlockKind::List {
                ordered,
                tight,
                items,
            } => self.render_list(*ordered, *tight, items),
            BlockKind::BlockQuote { children } => self.render_blockquote(children, &block.span),
            BlockKind::Table {
                alignments,
                header,
                rows,
            } => self.render_table(alignments, header, rows, &block.span),
            BlockKind::Rule => self.render_rule(&block.span),
            BlockKind::HtmlBlock { content_span } => {
                self.render_html_block(content_span, &block.span)
            }
            BlockKind::FootnoteDef { label, children } => {
                self.render_footnote_def(label, children, &block.span)
            }
        }
    }

    fn render_block_into(
        &mut self,
        block: &Block,
        prefix: &str,
        available_width: u16,
        prefix_style: Option<SemanticStyle>,
    ) {
        let parent_width = self.width;
        let first_child_line = self.lines.len();
        self.width = available_width;
        self.render_block(block);
        self.width = parent_width;

        let prefix_char_len = prefix.chars().count();
        let prefix_width = text_width(prefix);
        for rendered_line in &mut self.lines[first_child_line..] {
            rendered_line.styled.text.insert_str(0, prefix);
            for atom in &mut rendered_line.atoms {
                atom.columns.start += prefix_width;
                atom.columns.end += prefix_width;
            }
            let mut prefix_atoms = display_groups(prefix)
                .into_iter()
                .scan(0, |column, group| {
                    let width = text_width(&group);
                    let atom = crate::style::RenderedSourceAtom {
                        columns: *column..*column + width,
                        source: None,
                    };
                    *column += width;
                    Some(atom)
                })
                .collect::<Vec<_>>();
            prefix_atoms.append(&mut rendered_line.atoms);
            rendered_line.atoms = prefix_atoms;
            for span in &mut rendered_line.styled.spans {
                if prefix_style == Some(SemanticStyle::Quote) && span.style == SemanticStyle::Text {
                    span.style = SemanticStyle::Quote;
                }
                span.start_col += prefix_char_len;
                span.end_col += prefix_char_len;
            }
            if let Some(style) = prefix_style {
                rendered_line.styled.spans.push(Span {
                    start_col: 0,
                    end_col: prefix_char_len,
                    style,
                });
                rendered_line
                    .styled
                    .spans
                    .sort_by_key(|span| span.start_col);
            }
        }
    }

    // ── VW-1: Headings ───────────────────────────────────────────────

    fn render_heading(&mut self, level: u8, inlines: &[Inline], source: &Range<usize>) {
        let heading_style = match level {
            1 => SemanticStyle::Heading1,
            2 => SemanticStyle::Heading2,
            3 => SemanticStyle::Heading3,
            4 => SemanticStyle::Heading4,
            5 => SemanticStyle::Heading5,
            6 => SemanticStyle::Heading6,
            _ => SemanticStyle::Heading1,
        };

        // Build heading prefix glyph
        let prefix: String = match level {
            1 => "█ ".to_string(),
            2 => "▌ ".to_string(),
            3..=6 => {
                let dots = "▪".repeat(level as usize - 2);
                format!("{} ", dots)
            }
            _ => "# ".to_string(),
        };

        let mut mapped = self.render_inlines_preserving_breaks(inlines, heading_style);
        mapped.push_generated_at_start(&prefix, heading_style);
        let source_lines = paragraph_source_lines(self.highlighter.text(), source, &mapped.breaks);
        debug_assert_eq!(mapped.lines.len(), source_lines.len());

        let jump_line = self.lines.len();
        for (physical_line, source_line) in mapped.lines.into_iter().zip(source_lines) {
            for line in wrap_mapped_line(physical_line, self.width, 0) {
                self.make_content_line(line, source_line.clone());
            }
        }

        // Register heading as jump target
        self.jump_targets.push(JumpTarget {
            line: jump_line,
            kind: TargetKind::Heading(level),
        });
    }

    // ── VW-2: Paragraphs ─────────────────────────────────────────────

    fn render_paragraph(&mut self, inlines: &[Inline], source: &Range<usize>) {
        let first_line = self.lines.len();
        let first_link = self.link_index.len();
        let mapped = self.render_inlines_preserving_breaks(inlines, SemanticStyle::Text);
        let source_lines = paragraph_source_lines(self.highlighter.text(), source, &mapped.breaks);
        debug_assert_eq!(mapped.lines.len(), source_lines.len());
        for (physical_line, source_line) in mapped.lines.into_iter().zip(source_lines) {
            for line in wrap_mapped_line(physical_line, self.width, 0) {
                self.make_content_line(line, source_line.clone());
            }
        }
        for link_index in first_link..self.link_index.len() {
            self.jump_targets.push(JumpTarget {
                line: first_line,
                kind: TargetKind::Link(link_index),
            });
        }
    }

    // ── VW-3: Emphasis / VW-4: Inline code ───────────────────────────

    fn render_inlines_preserving_breaks<'b>(
        &mut self,
        inlines: &'b [Inline],
        default_style: SemanticStyle,
    ) -> MappedInlineLines<'b> {
        let mut mapped = MappedInlineLines::one(MappedLine::default());
        for inline in inlines {
            match inline {
                Inline::Text(leaf) => append_leaf(
                    mapped
                        .lines
                        .last_mut()
                        .expect("inline composition has one line"),
                    leaf,
                    default_style,
                ),
                Inline::Code(leaf) => append_leaf(
                    mapped
                        .lines
                        .last_mut()
                        .expect("inline composition has one line"),
                    leaf,
                    SemanticStyle::CodeSpan,
                ),
                Inline::FootnoteRef(leaf) => append_leaf(
                    mapped
                        .lines
                        .last_mut()
                        .expect("inline composition has one line"),
                    leaf,
                    SemanticStyle::Link,
                ),
                Inline::Html(leaf) => append_leaf(
                    mapped
                        .lines
                        .last_mut()
                        .expect("inline composition has one line"),
                    leaf,
                    SemanticStyle::HtmlRaw,
                ),
                _ => mapped.append(self.render_inline_preserving_breaks(inline, default_style)),
            }
        }
        mapped
    }

    fn render_inline_preserving_breaks<'b>(
        &mut self,
        inline: &'b Inline,
        default_style: SemanticStyle,
    ) -> MappedInlineLines<'b> {
        let mut line = MappedLine::default();
        match inline {
            Inline::Text(leaf) => append_leaf(&mut line, leaf, default_style),
            Inline::Code(leaf) => append_leaf(&mut line, leaf, SemanticStyle::CodeSpan),
            Inline::SoftBreak(leaf) | Inline::HardBreak(leaf) => {
                return MappedInlineLines::line_break(inline_leaf_source(leaf));
            }
            Inline::Emph(inner) => {
                return self.render_inlines_preserving_breaks(inner, SemanticStyle::Emphasis);
            }
            Inline::Strong(inner) => {
                return self.render_inlines_preserving_breaks(inner, SemanticStyle::Strong);
            }
            Inline::Strike(inner) => {
                return self.render_inlines_preserving_breaks(inner, SemanticStyle::Strikethrough);
            }
            Inline::Link {
                text: link_text,
                dest,
                ..
            } => {
                let marker = self.register_link(dest.clone());
                let mut mapped =
                    self.render_inlines_preserving_breaks(link_text, SemanticStyle::Link);
                mapped.push_generated_at_end(&format!(" [{}]", marker), SemanticStyle::Link);
                return mapped;
            }
            Inline::Image { alt, dest } => {
                let marker = self.register_link(dest.clone());
                let mut mapped = self.render_inlines_preserving_breaks(alt, SemanticStyle::Link);
                mapped.push_generated_at_start("⧉ ", SemanticStyle::Link);
                mapped.push_generated_at_end(&format!(" [{}]", marker), SemanticStyle::Link);
                return mapped;
            }
            Inline::FootnoteRef(leaf) => append_leaf(&mut line, leaf, SemanticStyle::Link),
            Inline::Html(leaf) => append_leaf(&mut line, leaf, SemanticStyle::HtmlRaw),
        }
        MappedInlineLines::one(line)
    }

    // ── VW-5: Fenced code blocks ─────────────────────────────────────

    fn render_code_fence(
        &mut self,
        lang: &Option<String>,
        content_span: &Range<usize>,
        indented: bool,
        source: &Range<usize>,
    ) {
        if indented {
            // Indented code block: same treatment minus language tag
            self.render_fenced_code_body(lang, content_span, source);
            return;
        }

        let first_fence_line = self.lines.len();

        // Fenced code block with gutter
        let gutter = "▏";
        let lang_tag = lang.as_deref().unwrap_or("");
        let fence_content = self
            .highlighter
            .text()
            .get(content_span.clone())
            .unwrap_or("");
        let highlighted = self
            .highlighter
            .highlight_fence_span(lang_tag, content_span);

        // Build gutter lines
        let lang_line_text = format!("{} {}", gutter, lang_tag);
        self.make_synthetic_styled_line(
            StyledLine {
                text: lang_line_text.clone(),
                spans: vec![Span {
                    start_col: 0,
                    end_col: gutter.chars().count(),
                    style: SemanticStyle::Muted,
                }],
            },
            source.start..content_span.start.min(source.end),
        );

        let mut line_start = content_span.start;
        let mut source_lines = fence_content.split_inclusive('\n');
        for line in highlighted {
            let line_source = source_lines.next().map_or_else(
                || content_span.clone(),
                |source_line| {
                    let end = line_start + source_line.len();
                    let span = line_start..end;
                    line_start = end;
                    span
                },
            );
            let mut mapped = mapped_code_from_styled(line, line_source.start);
            mapped.prepend_generated("▏ ", SemanticStyle::Muted);
            self.make_content_line(mapped, line_source);
        }

        // Closing fence
        self.make_synthetic_styled_line(
            StyledLine {
                text: gutter.to_string(),
                spans: vec![Span {
                    start_col: 0,
                    end_col: gutter.chars().count(),
                    style: SemanticStyle::Muted,
                }],
            },
            content_span.end.min(source.end)..source.end,
        );

        for line in &mut self.lines[first_fence_line..] {
            line.role = RenderedLineRole::CodeFence;
        }
        let document = self.highlighter.text();
        let source_start = document[..source.start.min(document.len())]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        let source_end = source.end
            + usize::from(
                document
                    .as_bytes()
                    .get(source.end)
                    .is_some_and(|byte| *byte == b'\n'),
            );
        self.code_fence_regions.push(RenderedCodeFenceRegion {
            rows: first_fence_line..self.lines.len(),
            source: source_start..source_end,
            opaque: false,
        });
    }

    fn render_fenced_code_body(
        &mut self,
        _lang: &Option<String>,
        content_span: &Range<usize>,
        source: &Range<usize>,
    ) {
        let content = if content_span.start < content_span.end {
            &self.highlighter.text()[content_span.clone()]
        } else {
            ""
        };

        let lines: Vec<StyledLine> = content
            .lines()
            .map(|line| StyledLine {
                text: line.to_string(),
                spans: Vec::new(),
            })
            .collect();

        let source_lines = source_line_spans(self.highlighter.text(), content_span);
        for (index, line) in lines.into_iter().enumerate() {
            let source_line = source_lines
                .get(index)
                .cloned()
                .unwrap_or_else(|| source.clone());
            self.make_content_line(
                mapped_code_from_styled(line, source_line.start),
                source_line,
            );
        }
    }

    // ── VW-6: Bulleted lists ─────────────────────────────────────────

    fn render_list(
        &mut self,
        ordered: Option<u64>,
        tight: bool,
        items: &[crate::rendered::blocks::ListItem],
    ) {
        self.render_list_at_depth(ordered, tight, items, 0);
    }

    fn render_list_at_depth(
        &mut self,
        ordered: Option<u64>,
        tight: bool,
        items: &[crate::rendered::blocks::ListItem],
        depth: usize,
    ) {
        for (index, item) in items.iter().enumerate() {
            if index > 0 && !tight {
                self.add_separator_before(item.span.clone());
            }
            let marker = match item.task {
                Some(true) => "☑".to_string(),
                Some(false) => "☐".to_string(),
                None => match ordered {
                    Some(start) => format!("{}.", start + index as u64),
                    None => match depth {
                        0 => "•".to_string(),
                        1 => "◦".to_string(),
                        _ => "▪".to_string(),
                    },
                },
            };
            self.render_list_item(item, depth, &marker);
        }
    }

    fn render_list_item(
        &mut self,
        item: &crate::rendered::blocks::ListItem,
        depth: usize,
        marker: &str,
    ) {
        let indent = "  ".repeat(depth);
        let first_prefix = format!("{indent}{marker} ");
        let prefix_char_len = first_prefix.chars().count();
        let continuation_prefix = " ".repeat(prefix_char_len);

        let available_width = self.width.saturating_sub(prefix_char_len as u16);
        let mut marker_pending = true;

        // Render children into this builder so document-level metadata is shared.
        for child in &item.children {
            if let BlockKind::List {
                ordered,
                tight,
                items,
            } = &child.kind
            {
                if marker_pending {
                    let marker_start = indent.chars().count();
                    self.make_generated_content_line(
                        StyledLine {
                            text: format!("{indent}{marker}"),
                            spans: vec![Span {
                                start_col: marker_start,
                                end_col: marker_start + marker.chars().count(),
                                style: SemanticStyle::ListMarker,
                            }],
                        },
                        item.span.clone(),
                    );
                    marker_pending = false;
                }
                self.render_list_at_depth(*ordered, *tight, items, depth + 1);
                continue;
            }

            let parent_width = self.width;
            let first_child_line = self.lines.len();
            self.width = available_width;
            self.render_block(child);
            self.width = parent_width;

            for rendered_line in &mut self.lines[first_child_line..] {
                let uses_marker = marker_pending && rendered_line.kind == LineKind::Content;
                let prefix = if uses_marker {
                    marker_pending = false;
                    &first_prefix
                } else {
                    &continuation_prefix
                };
                let prefix_width = text_width(prefix);

                if item.task == Some(true) {
                    for span in &mut rendered_line.styled.spans {
                        if span.style == SemanticStyle::Text {
                            span.style = SemanticStyle::Muted;
                        }
                    }
                }

                rendered_line.styled.text.insert_str(0, prefix);
                for atom in &mut rendered_line.atoms {
                    atom.columns.start += prefix_width;
                    atom.columns.end += prefix_width;
                }
                let mut prefix_atoms = display_groups(prefix)
                    .into_iter()
                    .scan(0, |column, group| {
                        let width = text_width(&group);
                        let atom = crate::style::RenderedSourceAtom {
                            columns: *column..*column + width,
                            source: None,
                        };
                        *column += width;
                        Some(atom)
                    })
                    .collect::<Vec<_>>();
                prefix_atoms.append(&mut rendered_line.atoms);
                rendered_line.atoms = prefix_atoms;
                for span in &mut rendered_line.styled.spans {
                    span.start_col += prefix_char_len;
                    span.end_col += prefix_char_len;
                }

                if uses_marker {
                    let marker_start = indent.chars().count();
                    rendered_line.styled.spans.push(Span {
                        start_col: marker_start,
                        end_col: marker_start + marker.chars().count(),
                        style: SemanticStyle::ListMarker,
                    });
                    rendered_line
                        .styled
                        .spans
                        .sort_by_key(|span| span.start_col);
                }
            }
        }
    }

    // ── VW-7: Task lists ─────────────────────────────────────────────

    // Handled within render_list_item via item.task field.

    // ── VW-8: Blockquotes ────────────────────────────────────────────

    fn render_blockquote(&mut self, children: &[Block], _source: &Range<usize>) {
        let quote_prefix = "┃ ";
        let reduced_width = self
            .width
            .saturating_sub(quote_prefix.chars().count() as u16);

        for child in children {
            self.render_block_into(
                child,
                quote_prefix,
                reduced_width,
                Some(SemanticStyle::Quote),
            );
        }
    }

    // ── VW-9: Tables ─────────────────────────────────────────────────

    fn render_table(
        &mut self,
        alignments: &[TableAlignment],
        header: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
        source: &Range<usize>,
    ) {
        let row_spans = markdown_table_row_spans(self.highlighter.text(), source, rows.len());
        let table_lines = table::render_table_with_rows(
            alignments,
            header,
            rows,
            source.clone(),
            self.width,
            &mut |dest| self.register_link(dest.to_owned()),
        );

        for line in table_lines {
            let (is_content, nearest_row) = match line.kind {
                table::RenderedTableLineKind::Content(row) => (true, row),
                table::RenderedTableLineKind::SyntheticNear(row) => (false, row),
            };
            let row_source = row_spans
                .get(nearest_row)
                .cloned()
                .unwrap_or_else(|| source.clone());
            let (styled, atoms) = line.into_parts();
            if is_content {
                self.lines.push(RenderedLine {
                    styled,
                    source: row_source.clone(),
                    kind: LineKind::Content,
                    role: RenderedLineRole::Document,
                    atoms,
                });
                self.set_last_content_source(row_source);
            } else {
                self.lines.push(RenderedLine {
                    styled,
                    source: row_source,
                    kind: LineKind::Synthetic,
                    role: RenderedLineRole::Document,
                    atoms,
                });
            }
        }
    }

    // ── VW-10: Thematic break ────────────────────────────────────────

    fn render_rule(&mut self, source: &Range<usize>) {
        // Full-width rule
        let rule_width = self.width as usize;
        let rule_text = "─".repeat(rule_width);

        self.make_generated_content_line(
            StyledLine {
                text: rule_text,
                spans: vec![Span {
                    start_col: 0,
                    end_col: rule_width,
                    style: SemanticStyle::Rule,
                }],
            },
            source.clone(),
        );
    }

    // ── VW-11: Links ─────────────────────────────────────────────────

    // Handled inline via register_link() in render_inlines.

    // ── VW-12: Images ────────────────────────────────────────────────

    // Handled inline via register_link() in render_inlines.

    // ── VW-13: HTML ──────────────────────────────────────────────────

    fn render_html_block(&mut self, content_span: &Range<usize>, source: &Range<usize>) {
        let content = if content_span.start < content_span.end {
            &self.highlighter.text()[content_span.clone()]
        } else {
            ""
        };

        // Render HTML verbatim in muted monospace style
        let html_lines = source_line_spans(self.highlighter.text(), content_span);
        for (index, line) in content.lines().enumerate() {
            let line_source = html_lines
                .get(index)
                .cloned()
                .unwrap_or_else(|| source.clone());
            self.make_source_content_line(
                StyledLine {
                    text: line.to_string(),
                    spans: vec![Span {
                        start_col: 0,
                        end_col: line.chars().count(),
                        style: SemanticStyle::HtmlRaw,
                    }],
                },
                line_source.clone(),
                line_source.start,
            );
        }
    }

    // ── VW-14: Footnotes ─────────────────────────────────────────────

    fn render_footnote_def(&mut self, label: &str, children: &[Block], source: &Range<usize>) {
        // Store for later appending at document end
        self.footnote_defs.push(FootnoteDef {
            label: label.to_string(),
            children: children.to_vec(),
            source: source.clone(),
        });
    }

    fn append_footnotes(&mut self) {
        if self.footnote_defs.is_empty() {
            return;
        }

        self.add_synthetic_blank(Range { start: 0, end: 0 });

        // Footnotes separator
        let separator = "─ footnotes ─";
        self.make_synthetic_styled_line(
            StyledLine {
                text: separator.to_string(),
                spans: vec![Span {
                    start_col: 0,
                    end_col: separator.chars().count(),
                    style: SemanticStyle::Rule,
                }],
            },
            Range { start: 0, end: 0 },
        );

        let footnote_defs = self.footnote_defs.clone();
        for fd in &footnote_defs {
            // Reference marker
            let marker = format!("[{}]: ", fd.label);
            self.make_generated_content_line(
                StyledLine {
                    text: marker.clone(),
                    spans: vec![Span {
                        start_col: 0,
                        end_col: marker.chars().count(),
                        style: SemanticStyle::Link,
                    }],
                },
                fd.source.clone(),
            );

            // Render footnote body
            for child in &fd.children {
                self.render_block(child);
            }
        }
    }

    fn append_link_index(&mut self) {
        if self.link_index.is_empty() {
            return;
        }

        // Links separator
        self.make_synthetic_styled_line(link_footer_separator_style(), Range { start: 0, end: 0 });

        let link_index = self.link_index.clone();
        for (index, (marker, dest)) in link_index.iter().enumerate() {
            let line = self.lines.len();
            self.make_synthetic_styled_line(
                link_footer_entry_style(*marker, dest),
                Range { start: 0, end: 0 },
            );
            self.jump_targets.push(JumpTarget {
                line,
                kind: TargetKind::Link(index),
            });
        }
    }

    // ── FR-3.6: Front matter panel ───────────────────────────────────

    fn render_front_matter(&mut self, block: &Block) {
        let fm_span = &block.span;
        let key_count = match crate::frontmatter::parse_front_matter(self.highlighter.text()) {
            crate::frontmatter::FrontMatter::Yaml(Ok(value))
            | crate::frontmatter::FrontMatter::Toml(Ok(value)) => {
                value.as_map().map_or(0, |map| map.len())
            }
            _ => 0,
        };
        self.render_fm_panel(fm_span, self.front_matter_collapsed, key_count);
    }

    fn render_fm_panel(&mut self, source: &Range<usize>, collapsed: bool, key_count: usize) {
        let physical_lines = source_line_spans(self.highlighter.text(), source);
        let Some(opening_source) = physical_lines.first().cloned() else {
            return;
        };
        let opening_delimiter =
            self.highlighter.text()[opening_source.clone()].trim_end_matches(['\r', '\n']);
        let has_closing_delimiter = physical_lines.last().is_some_and(|line_source| {
            physical_lines.len() > 1
                && self.highlighter.text()[line_source.clone()].trim_end_matches(['\r', '\n'])
                    == opening_delimiter
        });

        if collapsed {
            let mut text = format!("▸ metadata ({key_count} keys)");
            text = text.chars().take(self.width as usize).collect();
            self.make_generated_metadata_line(
                StyledLine {
                    spans: vec![Span {
                        start_col: 0,
                        end_col: text.chars().count(),
                        style: SemanticStyle::FmDelimiter,
                    }],
                    text,
                },
                opening_source,
            );
            return;
        }

        let last_index = physical_lines.len().saturating_sub(1);
        for (index, line_source) in physical_lines.into_iter().enumerate() {
            if index == 0 || (index == last_index && has_closing_delimiter) {
                let text = metadata_border(self.width as usize, index == 0);
                self.make_generated_metadata_line(
                    StyledLine {
                        spans: vec![Span {
                            start_col: 0,
                            end_col: text.chars().count(),
                            style: SemanticStyle::FmDelimiter,
                        }],
                        text,
                    },
                    line_source,
                );
                continue;
            }

            let source_line_number = self.highlighter.text()[..line_source.start]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            let styled = self
                .highlighter
                .highlight_lines(source_line_number..source_line_number + 1)
                .into_iter()
                .next()
                .unwrap_or_else(|| StyledLine {
                    text: self.highlighter.text()[line_source.clone()]
                        .trim_end_matches(['\r', '\n'])
                        .to_string(),
                    spans: Vec::new(),
                });
            self.render_metadata_body_line(styled, line_source);
        }
    }

    fn make_metadata_line(&mut self, mapped: MappedLine<'_>, source: Range<usize>) {
        let (styled, atoms) = mapped.into_parts();
        self.lines.push(RenderedLine {
            styled,
            source: source.clone(),
            kind: LineKind::Content,
            role: RenderedLineRole::Metadata,
            atoms,
        });
        self.set_last_content_source(source);
    }

    fn make_generated_metadata_line(&mut self, styled: StyledLine, source: Range<usize>) {
        self.make_metadata_line(mapped_from_styled(styled, None), source);
    }

    fn render_metadata_body_line(&mut self, styled: StyledLine, source: Range<usize>) {
        let width = self.width as usize;
        let mapped = mapped_from_styled(styled, Some(source.start));
        if width < 4 {
            for mut line in wrap_mapped_line(mapped, self.width, 0) {
                while line.width() > width {
                    line.fragments.pop();
                }
                self.make_metadata_line(line, source.clone());
            }
            return;
        }

        let content_width = self.width.saturating_sub(4).max(1);
        for mut line in wrap_mapped_line(mapped, content_width, 0) {
            let body_width = line.width();
            let padding = content_width as usize - body_width.min(content_width as usize);
            line.prepend_generated("│ ", SemanticStyle::FmDelimiter);
            line.push_generated(&" ".repeat(padding), SemanticStyle::Text);
            line.push_generated(" │", SemanticStyle::FmDelimiter);
            self.make_metadata_line(line, source.clone());
        }
    }
}

fn rendered_line_numbers(
    lines: &[RenderedLine],
    text_len: usize,
    line_starts: &[usize],
) -> Vec<Option<usize>> {
    let mut previous_content_source: Option<Range<usize>> = None;
    lines
        .iter()
        .map(|line| {
            if line.kind != LineKind::Content
                || previous_content_source.as_ref() == Some(&line.source)
            {
                return None;
            }
            previous_content_source = Some(line.source.clone());
            let start = line.source.start.min(text_len);
            Some(line_starts.partition_point(|line_start| *line_start <= start))
        })
        .collect()
}

fn link_footer_separator_style() -> StyledLine {
    let separator = "─ links ─";
    StyledLine {
        text: separator.to_string(),
        spans: vec![Span {
            start_col: 0,
            end_col: separator.chars().count(),
            style: SemanticStyle::Rule,
        }],
    }
}

fn link_footer_entry_style(marker: usize, destination: &str) -> StyledLine {
    let marker_text = format!("[{marker}]");
    let marker_end = marker_text.chars().count();
    StyledLine {
        text: format!("{marker_text} {destination}"),
        spans: vec![
            Span {
                start_col: 0,
                end_col: marker_end,
                style: SemanticStyle::Link,
            },
            Span {
                start_col: marker_end + 1,
                end_col: marker_end + 1 + destination.chars().count(),
                style: SemanticStyle::LinkUrl,
            },
        ],
    }
}

/// Synthesize one appendix row with the same mapped-cell path as a full build.
pub(crate) fn link_footer_row(
    row: usize,
    link: Option<(usize, &str)>,
    source: Range<usize>,
) -> RenderedLine {
    let styled = match row {
        0 => StyledLine {
            text: String::new(),
            spans: Vec::new(),
        },
        1 => link_footer_separator_style(),
        _ => {
            let (marker, destination) = link.expect("link appendix entry must have a destination");
            link_footer_entry_style(marker, destination)
        }
    };
    let (styled, atoms) = mapped_from_styled(styled, None).into_parts();
    RenderedLine {
        styled,
        source,
        kind: LineKind::Synthetic,
        role: RenderedLineRole::Document,
        atoms,
    }
}

fn source_blank_line_before(text: &str, next_source_start: usize) -> Option<Range<usize>> {
    let next_source_start = next_source_start.min(text.len());
    let current_line_start = text[..next_source_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let previous_end = current_line_start;
    let before_terminator = previous_end.checked_sub(1)?;
    let previous_start = text[..before_terminator]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let mut content_end = before_terminator;
    if content_end > previous_start && text.as_bytes().get(content_end - 1) == Some(&b'\r') {
        content_end -= 1;
    }
    text[previous_start..content_end]
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t'))
        .then_some(previous_start..previous_end)
}

// ── Footnote storage ────────────────────────────────────────────────────────

#[derive(Clone)]
struct FootnoteDef {
    label: String,
    children: Vec<Block>,
    source: Range<usize>,
}

/// Map logical table rows to their exact Markdown source lines, excluding the
/// alignment delimiter line between the header and body.
fn markdown_table_row_spans(
    text: &str,
    source: &Range<usize>,
    body_rows: usize,
) -> Vec<Range<usize>> {
    let Some(table_source) = text.get(source.clone()) else {
        return vec![source.clone()];
    };
    let mut physical = Vec::new();
    let mut start = source.start;
    for line in table_source.split_inclusive('\n') {
        let end = start + line.len();
        physical.push(start..end);
        start = end;
    }
    if start < source.end {
        physical.push(start..source.end);
    }

    let mut logical = Vec::with_capacity(body_rows + 1);
    if let Some(header) = physical.first() {
        logical.push(header.clone());
    }
    logical.extend(physical.into_iter().skip(2).take(body_rows));
    logical
}

fn source_line_spans(text: &str, source: &Range<usize>) -> Vec<Range<usize>> {
    let Some(source_text) = text.get(source.clone()) else {
        return vec![source.clone()];
    };
    let mut spans = Vec::new();
    let mut start = source.start;
    for line in source_text.split_inclusive('\n') {
        let end = start + line.len();
        spans.push(start..end);
        start = end;
    }
    if start < source.end {
        spans.push(start..source.end);
    }
    spans
}

/// Render one existing fenced-code source line with the same mapped atoms and
/// generated gutter as the complete block builder.
pub(crate) fn code_fence_line_from_source(
    highlighter: &syntax::Highlighter,
    lang: &str,
    source: Range<usize>,
) -> Option<RenderedLine> {
    let line_index = highlighter
        .line_starts()
        .partition_point(|start| *start <= source.start)
        .saturating_sub(1);
    let styled = if highlighter.line_starts()[line_index] == source.start {
        highlighter
            .highlight_lines(line_index..line_index + 1)
            .pop()?
    } else {
        highlighter
            .highlight_snippet(lang, &highlighter.text()[source.clone()])
            .into_iter()
            .next()?
    };
    Some(mapped_code_fence_line(styled, source))
}

pub(crate) fn code_fence_lines_from_source(
    highlighter: &syntax::Highlighter,
    lang: &str,
    sources: &[Range<usize>],
) -> Option<Vec<RenderedLine>> {
    let first = sources.first()?;
    let first_line = highlighter
        .line_starts()
        .partition_point(|start| *start <= first.start)
        .saturating_sub(1);
    if highlighter.line_starts()[first_line] == first.start
        && sources.iter().enumerate().all(|(index, source)| {
            highlighter.line_starts().get(first_line + index) == Some(&source.start)
        })
    {
        let styles = highlighter.highlight_lines(first_line..first_line + sources.len());
        if styles.len() == sources.len() {
            return Some(
                styles
                    .into_iter()
                    .zip(sources.iter().cloned())
                    .map(|(styled, source)| mapped_code_fence_line(styled, source))
                    .collect(),
            );
        }
    }
    sources
        .iter()
        .cloned()
        .map(|source| code_fence_line_from_source(highlighter, lang, source))
        .collect()
}

fn mapped_code_fence_line(styled: StyledLine, source: Range<usize>) -> RenderedLine {
    let mut mapped = mapped_code_from_styled(styled, source.start);
    mapped.prepend_generated("▏ ", SemanticStyle::Muted);
    let (styled, atoms) = mapped.into_parts();
    RenderedLine {
        styled,
        source,
        kind: LineKind::Content,
        role: RenderedLineRole::CodeFence,
        atoms,
    }
}

fn paragraph_source_lines(
    text: &str,
    source: &Range<usize>,
    breaks: &[Range<usize>],
) -> Vec<Range<usize>> {
    if breaks.is_empty() {
        return vec![source.clone()];
    }

    let first_start = text[..source.start.min(text.len())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let mut lines = Vec::with_capacity(breaks.len() + 1);
    let mut start = first_start;
    for line_break in breaks {
        let end = line_break.end.min(text.len()).max(start);
        lines.push(start..end);
        start = end;
    }
    lines.push(start..source.end.min(text.len()).max(start));
    lines
}

fn inline_leaf_source(leaf: &InlineLeaf) -> Range<usize> {
    leaf.atoms
        .first()
        .map(|atom| atom.source.clone())
        .expect("break leaves always carry their parser span")
}

fn append_leaf<'a>(line: &mut MappedLine<'a>, leaf: &'a InlineLeaf, style: SemanticStyle) {
    line.fragments.reserve(leaf.atoms.len());
    for atom in &leaf.atoms {
        line.push(atom.text.as_str(), style, Some(atom.source.clone()));
    }
}

fn mapped_from_styled(styled: StyledLine, visible_start: Option<usize>) -> MappedLine<'static> {
    mapped_from_styled_with_tab_stops(styled, visible_start, None)
}

fn mapped_code_from_styled(styled: StyledLine, visible_start: usize) -> MappedLine<'static> {
    mapped_from_styled_with_tab_stops(styled, Some(visible_start), Some(4))
}

fn mapped_from_styled_with_tab_stops(
    styled: StyledLine,
    visible_start: Option<usize>,
    tab_stop: Option<usize>,
) -> MappedLine<'static> {
    let mut mapped = MappedLine::default();
    let mut char_offset = 0;
    let mut byte_offset = 0;
    let mut display_column = 0;
    for group in display_groups(&styled.text) {
        let char_len = group.chars().count();
        let style = styled
            .spans
            .iter()
            .rev()
            .find(|span| span.start_col <= char_offset && char_offset < span.end_col)
            .map_or(SemanticStyle::Text, |span| span.style);
        let source =
            visible_start.map(|start| start + byte_offset..start + byte_offset + group.len());
        byte_offset += group.len();
        char_offset += char_len;
        let visible = match tab_stop {
            Some(stop) if group == "\t" => " ".repeat(stop - display_column % stop),
            _ => group,
        };
        display_column += visible.width();
        mapped.push(visible, style, source);
    }
    mapped
}

fn display_groups(text: &str) -> Vec<String> {
    let mut groups: Vec<String> = Vec::new();
    for character in text.chars() {
        if character == '\t' {
            groups.push(character.to_string());
        } else if character.width().unwrap_or(0) == 0 {
            if let Some(previous) = groups.last_mut() {
                previous.push(character);
            } else {
                groups.push(character.to_string());
            }
        } else {
            groups.push(character.to_string());
        }
    }
    groups
}

fn metadata_border(width: usize, opening: bool) -> String {
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return if opening { "┌" } else { "└" }.to_string();
    }
    let (left, right) = if opening {
        ('┌', '┐')
    } else {
        ('└', '┘')
    };
    if !opening || width < 12 {
        return format!("{left}{}{right}", "─".repeat(width - 2));
    }
    let label = "─ metadata ";
    format!(
        "{left}{label}{}{right}",
        "─".repeat(width.saturating_sub(label.chars().count() + 2))
    )
}

// ── Re-exports ─────────────────────────────────────────────────────────────

pub(crate) use blocks::*;
pub(crate) use retained::ModelChange;
pub(crate) use retained::ModelEditScope;
#[cfg(test)]
pub(crate) use retained::ModelWork;
pub(crate) use retained::RetainedBlockModel;
pub(crate) use rows::{RetainedRows, RowShift, RowWindowChange};
pub(crate) use wrap::{text_width, wrap_source_line};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "exact 1 MiB code-row feasibility diagnostic is run by its benchmark target"]
    fn acceptance_1mb_source_highlight_builds_exact_code_rows() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/kitchen-sink-1mb.md");
        let text = std::fs::read_to_string(path).unwrap();
        let highlighter = syntax::Highlighter::new(&text);
        let model = BlockModel::build(&text, crate::frontmatter::front_matter_span(&text));
        let layout = RenderedLayout::build(&model, 100, &highlighter);
        for (language, first_line) in [("rust", 3000), ("go", 20000)] {
            let started = std::time::Instant::now();
            let highlighted = highlighter.highlight_lines(first_line..first_line + 15);
            let highlight_ns = started.elapsed().as_nanos();
            let started = std::time::Instant::now();
            assert_eq!(
                highlighted,
                highlighter.highlight_lines(first_line..first_line + 15)
            );
            let warm_ns = started.elapsed().as_nanos();
            for (index, styled) in highlighted.into_iter().enumerate() {
                let line = first_line + index;
                let source = highlighter.line_starts()[line]..highlighter.line_starts()[line + 1];
                let mut mapped = mapped_code_from_styled(styled, source.start);
                mapped.prepend_generated("▏ ", SemanticStyle::Muted);
                let (styled, atoms) = mapped.into_parts();
                let candidate = RenderedLine {
                    styled,
                    source: source.clone(),
                    kind: LineKind::Content,
                    role: RenderedLineRole::CodeFence,
                    atoms,
                };
                let expected = layout
                    .lines
                    .iter()
                    .find(|row| {
                        row.role == RenderedLineRole::CodeFence
                            && row.kind == LineKind::Content
                            && row.source == source
                    })
                    .unwrap();
                assert_eq!(candidate, *expected, "{language} line {line}");
            }
            println!("CODE_ROWS\t{language}\t{highlight_ns}\t{warm_ns}\t15");
        }
    }

    #[test]
    fn inline_composition_borrows_parser_leaf_until_row_materialization() {
        let leaf = InlineLeaf {
            text: "é".to_string(),
            atoms: vec![crate::rendered::blocks::InlineAtom {
                text: "é".to_string(),
                source: 3..5,
            }],
        };
        let mut line = MappedLine::default();
        append_leaf(&mut line, &leaf, SemanticStyle::Emphasis);
        assert!(matches!(
            line.fragments[0].text,
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(line.fragments[0].text.as_ptr(), leaf.atoms[0].text.as_ptr());
        let (styled, atoms) = line.into_parts();
        assert_eq!(styled.text, "é");
        assert_eq!(atoms[0].source, Some(3..5));
    }

    #[test]
    fn block_boundaries_partition_rows_and_global_metadata_without_copying() {
        let text = concat!(
            "---\ntitle: Demo\n---\n\n",
            "# Heading [link](https://example.invalid)\n\n",
            "```rust\nfn main() {}\n```\n\n",
            "A [^note] and [second](https://example.invalid/second).\n\n",
            "[^note]: Footnote body.\n",
        );
        let model = BlockModel::build(text, crate::frontmatter::front_matter_span(text));
        let highlighter = syntax::Highlighter::new(text);
        let (layout, fences, boundaries) =
            RenderedLayout::build_with_boundaries(&model, 42, &highlighter, false);
        assert_eq!(boundaries.len(), model.blocks.len() + 2);
        for (ranges, total) in [
            (
                boundaries.iter().map(|part| &part.rows).collect::<Vec<_>>(),
                layout.lines.len(),
            ),
            (
                boundaries
                    .iter()
                    .map(|part| &part.targets)
                    .collect::<Vec<_>>(),
                layout.jump_targets.len(),
            ),
            (
                boundaries
                    .iter()
                    .map(|part| &part.links)
                    .collect::<Vec<_>>(),
                layout.link_index.len(),
            ),
            (
                boundaries
                    .iter()
                    .map(|part| &part.fences)
                    .collect::<Vec<_>>(),
                fences.len(),
            ),
        ] {
            assert_eq!(ranges.first().unwrap().start, 0);
            assert_eq!(ranges.last().unwrap().end, total);
            assert!(ranges.windows(2).all(|pair| pair[0].end == pair[1].start));
        }
        assert_eq!(layout.line_numbers.len(), layout.lines.len());
        let footer = &boundaries.last().unwrap().rows;
        assert!(footer.len() > 2);
        for (local, row) in footer.clone().enumerate() {
            let link = local
                .checked_sub(2)
                .map(|index| (index, layout.link_index[index].1.as_str()));
            assert_eq!(
                link_footer_row(local, link, layout.lines[row].source.clone()),
                layout.lines[row]
            );
        }
    }

    #[test]
    fn blank_line_before_block_is_exact_for_lf_crlf_and_container_spans() {
        for text in ["- result\n\n## Pass\n", "- 東京\r\n\r\n## Pass\r\n"] {
            let next = text.find("## Pass").unwrap();
            let expected_start = text[..next - 1].rfind('\n').map_or(0, |index| index + 1);
            assert_eq!(
                source_blank_line_before(text, next),
                Some(expected_start..next)
            );
        }

        let adjacent = "- result\n## Pass\n";
        assert_eq!(
            source_blank_line_before(adjacent, adjacent.find("## Pass").unwrap()),
            None
        );
    }

    #[test]
    fn rendered_blank_line_ranges_are_exact_for_lf_crlf_and_unicode() {
        for (text, expected) in [
            (
                "alpha beta gamma delta epsilon zeta eta theta 東京\n\n# next\n",
                53..54,
            ),
            (
                "alpha beta gamma delta epsilon zeta eta theta 東京\r\n\r\n# next\r\n",
                54..56,
            ),
        ] {
            let model = BlockModel::build(text, None);
            let highlighter = syntax::Highlighter::new(text);
            let layout = RenderedLayout::build(&model, 12, &highlighter);
            let blank_row = layout
                .line_numbers
                .iter()
                .position(|line_number| *line_number == Some(2))
                .expect("physical blank row must retain line two");
            let blank = &layout.lines[blank_row];
            assert_eq!(blank.kind, LineKind::Content);
            assert_eq!(blank.source, expected);
            assert!(blank.styled.text.is_empty());
            assert!(blank.atoms.is_empty());
        }
    }

    #[test]
    fn rendered_line_number_index_preserves_content_and_synthetic_semantics() {
        fn line(source: Range<usize>, kind: LineKind) -> RenderedLine {
            RenderedLine {
                styled: StyledLine {
                    text: String::new(),
                    spans: Vec::new(),
                },
                source,
                kind,
                role: RenderedLineRole::Document,
                atoms: Vec::new(),
            }
        }

        let text = "first\nsecond\nthird";
        let lines = vec![
            line(0..5, LineKind::Content),
            line(0..5, LineKind::Content),
            line(6..12, LineKind::Synthetic),
            line(6..12, LineKind::Content),
            line(13..18, LineKind::Content),
        ];
        assert_eq!(
            rendered_line_numbers(
                &lines,
                text.len(),
                syntax::Highlighter::new(text).line_starts()
            ),
            vec![Some(1), None, None, Some(2), Some(3)]
        );
    }

    #[test]
    fn heading_text_inherits_its_level_style() {
        let text = "# one\n\n## two\n\n### three\n\n#### four\n\n##### five\n\n###### six\n";
        let model = BlockModel::build(text, None);
        let highlighter = syntax::Highlighter::new(text);
        let layout = RenderedLayout::build(&model, 80, &highlighter);

        for (label, expected_style) in [
            ("one", SemanticStyle::Heading1),
            ("two", SemanticStyle::Heading2),
            ("three", SemanticStyle::Heading3),
            ("four", SemanticStyle::Heading4),
            ("five", SemanticStyle::Heading5),
            ("six", SemanticStyle::Heading6),
        ] {
            let line = layout
                .lines
                .iter()
                .find(|line| line.styled.text.contains(label))
                .unwrap_or_else(|| panic!("missing rendered heading {label:?}"));
            assert!(
                line.styled.spans.iter().any(|span| {
                    span.style == expected_style && span_text(&line.styled, span).contains(label)
                }),
                "heading text {label:?} must use {expected_style:?}: {:?}",
                line.styled.spans
            );
        }
    }

    #[test]
    fn heading_inline_styles_override_the_heading_level() {
        let text = "## plain *emphasis* `code`\n";
        let model = BlockModel::build(text, None);
        let highlighter = syntax::Highlighter::new(text);
        let layout = RenderedLayout::build(&model, 80, &highlighter);
        let heading = layout
            .lines
            .iter()
            .find(|line| line.styled.text.contains("plain"))
            .expect("rendered heading");

        for (content, expected_style) in [
            ("plain ", SemanticStyle::Heading2),
            ("emphasis", SemanticStyle::Emphasis),
            ("code", SemanticStyle::CodeSpan),
        ] {
            assert!(
                heading.styled.spans.iter().any(|span| {
                    span.style == expected_style
                        && span_text(&heading.styled, span).contains(content)
                }),
                "heading content {content:?} must use {expected_style:?}: {:?}",
                heading.styled.spans
            );
        }
    }

    #[test]
    fn source_and_rendered_payload_styles_are_consistent() {
        for (front_matter, fm_key, fm_value) in [
            (
                "---\nyaml_key_token: yaml_value_token\n---\n",
                "yaml_key_token",
                "yaml_value_token",
            ),
            (
                "+++\ntoml_key_token = 424242\n+++\n",
                "toml_key_token",
                "424242",
            ),
        ] {
            let text = format!(
                "{front_matter}\n\
# heading_one\n\n\
## heading_two\n\n\
### heading_three\n\n\
#### heading_four\n\n\
##### heading_five\n\n\
###### heading_six\n\n\
setext_one\n===========\n\n\
setext_two\n-----------\n\n\
plain_payload *emphasis_payload* **strong_payload** ~~strike_payload~~ `inline_code_payload` [link_payload](https://destination-token.example/path)\n\n\
- list_payload\n\n\
| table_header_payload | *table_header_emphasis* | table_header_three | table_header_four | table_header_five |\n\
| --- | --- | --- | --- | --- |\n\
| `table_body_code` | **table_body_strong** | ~~table_body_strike~~ | [table_body_link](https://table-body-destination.example/path) | <table-body-html>table_body_html_content</table-body-html> |\n\n\
> quote_outer_payload\n\
> > quote_nested_payload *quote_emphasis_payload*\n\n\
<div>html_payload</div>\n\n\
```rust\n\
fn known_function_payload() {{\n\
    let known_base_界 = \"known_string_payload\";\n\
}}\n\
```\n\n\
```unknown-language\n\
unknown_code_payload\n\
```\n"
            );
            let highlighter = syntax::Highlighter::new(&text);
            let source = highlighter.highlight_lines(0..usize::MAX);
            let model = BlockModel::build(&text, crate::frontmatter::front_matter_span(&text));
            let layout = RenderedLayout::build(&model, 160, &highlighter);

            let mut expected = vec![
                ("heading_one", SemanticStyle::Heading1),
                ("heading_two", SemanticStyle::Heading2),
                ("heading_three", SemanticStyle::Heading3),
                ("heading_four", SemanticStyle::Heading4),
                ("heading_five", SemanticStyle::Heading5),
                ("heading_six", SemanticStyle::Heading6),
                ("setext_one", SemanticStyle::Heading1),
                ("setext_two", SemanticStyle::Heading2),
                ("plain_payload", SemanticStyle::Text),
                ("emphasis_payload", SemanticStyle::Emphasis),
                ("strong_payload", SemanticStyle::Strong),
                ("strike_payload", SemanticStyle::Strikethrough),
                ("inline_code_payload", SemanticStyle::CodeSpan),
                ("link_payload", SemanticStyle::Link),
                (
                    "https://destination-token.example/path",
                    SemanticStyle::LinkUrl,
                ),
                ("list_payload", SemanticStyle::Text),
                ("table_header_payload", SemanticStyle::Strong),
                ("table_header_emphasis", SemanticStyle::Emphasis),
                ("table_body_code", SemanticStyle::CodeSpan),
                ("table_body_strong", SemanticStyle::Strong),
                ("table_body_strike", SemanticStyle::Strikethrough),
                ("table_body_link", SemanticStyle::Link),
                ("table-body-html", SemanticStyle::HtmlRaw),
                ("table_body_html_content", SemanticStyle::Text),
                ("quote_outer_payload", SemanticStyle::Quote),
                ("quote_nested_payload", SemanticStyle::Quote),
                ("quote_emphasis_payload", SemanticStyle::Emphasis),
                ("html_payload", SemanticStyle::HtmlRaw),
                ("known_function_payload", SemanticStyle::Function),
                ("known_base_界", SemanticStyle::CodeBlock),
                ("known_string_payload", SemanticStyle::StringLit),
                ("unknown_code_payload", SemanticStyle::CodeBlock),
            ];
            expected.extend([
                (fm_key, SemanticStyle::FmKey),
                (fm_value, SemanticStyle::FmValue),
            ]);

            for (token, expected_style) in expected {
                let source_style = source_style_for_token(&source, token);
                let rendered_style = rendered_style_for_token(&layout, token);
                assert_eq!(
                    source_style, expected_style,
                    "wrong source role for {token:?}: {source:?}"
                );
                assert_eq!(
                    rendered_style, expected_style,
                    "wrong rendered role for {token:?}"
                );
                assert_eq!(
                    source_style, rendered_style,
                    "source/rendered role drift for {token:?}"
                );
            }

            let rendered_text = layout
                .lines
                .iter()
                .map(|line| line.styled.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("*emphasis_payload*"));
            assert!(text.contains("`inline_code_payload`"));
            assert!(!rendered_text.contains("*emphasis_payload*"));
            assert!(!rendered_text.contains("`inline_code_payload`"));

            for (line_token, glyph) in [
                ("heading_one", "█"),
                ("list_payload", "•"),
                ("quote_outer_payload", "┃"),
                ("known_base_界", "▏"),
                ("table_header_payload", "│"),
                ("https://destination-token.example/path", "[0]"),
            ] {
                assert_generated_glyph_is_source_less(&layout, line_token, glyph);
            }
        }
    }

    #[test]
    fn unicode_front_matter_panel_spans_select_key_and_value() {
        let text = "---\ntítulo: café\n---\n";
        let layout = front_matter_layout(text);
        let row = layout
            .lines
            .iter()
            .find(|line| line.styled.text.contains("título"))
            .expect("front-matter row should be rendered");
        let key_span = row
            .styled
            .spans
            .iter()
            .find(|span| span.style == SemanticStyle::FmKey)
            .expect("front-matter key should be styled");
        let value_span = row
            .styled
            .spans
            .iter()
            .find(|span| span.style == SemanticStyle::FmValue)
            .expect("front-matter value should be styled");

        assert_eq!(span_text(&row.styled, key_span), "título");
        assert_eq!(span_text(&row.styled, value_span), "café");
        assert!(value_span.end_col <= row.styled.text.chars().count());
    }

    #[test]
    fn front_matter_border_does_not_shift_ascii_value_span() {
        let text = "---\nkey: value\n---\n";
        let layout = front_matter_layout(text);
        let row = layout
            .lines
            .iter()
            .find(|line| line.styled.text.contains("key"))
            .expect("front-matter row should be rendered");
        let value_span = row
            .styled
            .spans
            .iter()
            .find(|span| span.style == SemanticStyle::FmValue)
            .expect("front-matter value should be styled");

        assert!(row.styled.text.starts_with('│'));
        assert_eq!(span_text(&row.styled, value_span), "value");
    }

    #[test]
    fn unterminated_front_matter_keeps_the_final_metadata_line() {
        for text in ["---\ntitle: café", "+++\ntitle = \"café\""] {
            let layout = front_matter_layout(text);
            let row = layout
                .lines
                .iter()
                .find(|line| line.styled.text.contains("title"))
                .expect("unterminated final metadata line should be rendered");
            assert_eq!(row.role, RenderedLineRole::Metadata);
            assert_eq!(row.source, text.find("title").unwrap()..text.len());
            let owned_source = row
                .atoms
                .iter()
                .filter_map(|atom| atom.source.as_ref())
                .map(|source| &text[source.clone()])
                .collect::<String>();
            assert!(owned_source.contains("title"));
            assert!(!layout
                .lines
                .iter()
                .any(|line| line.styled.text.starts_with('└')));
        }
    }

    #[test]
    fn named_and_numeric_entities_own_their_complete_source() {
        for (text, entity) in [
            ("A &amp; B\n", "&amp;"),
            ("A &#38; B\n", "&#38;"),
            ("A &#x26; B\n", "&#x26;"),
            ("A &fjlig; B\n", "&fjlig;"),
        ] {
            let model = BlockModel::build(text, None);
            let highlighter = syntax::Highlighter::new(text);
            let layout = RenderedLayout::build(&model, 80, &highlighter);
            let entity_start = text.find(entity).unwrap();
            assert!(layout
                .lines
                .iter()
                .flat_map(|line| &line.atoms)
                .any(|atom| atom.source == Some(entity_start..entity_start + entity.len())));
        }
    }

    fn front_matter_layout(text: &str) -> RenderedLayout {
        let model = BlockModel::build(text, Some(0..text.len()));
        let highlighter = syntax::Highlighter::new(text);
        RenderedLayout::build(&model, 80, &highlighter)
    }

    fn span_text(line: &StyledLine, span: &Span) -> String {
        line.text
            .chars()
            .skip(span.start_col)
            .take(span.end_col - span.start_col)
            .collect()
    }

    fn source_style_for_token(lines: &[StyledLine], token: &str) -> SemanticStyle {
        let line = lines
            .iter()
            .find(|line| line.text.contains(token))
            .unwrap_or_else(|| panic!("source is missing token {token:?}"));
        style_for_token(&line.text, &line.spans, token)
    }

    fn rendered_style_for_token(layout: &RenderedLayout, token: &str) -> SemanticStyle {
        let line = layout
            .lines
            .iter()
            .find(|line| line.styled.text.contains(token))
            .unwrap_or_else(|| panic!("rendered layout is missing token {token:?}"));
        style_for_token(&line.styled.text, &line.styled.spans, token)
    }

    fn style_for_token(text: &str, spans: &[Span], token: &str) -> SemanticStyle {
        let byte_start = text
            .find(token)
            .unwrap_or_else(|| panic!("missing token {token:?} in {text:?}"));
        let start = text[..byte_start].chars().count();
        let end = start + token.chars().count();
        spans
            .iter()
            .find(|span| span.start_col <= start && span.end_col >= end)
            .map_or(SemanticStyle::Text, |span| span.style)
    }

    fn assert_generated_glyph_is_source_less(
        layout: &RenderedLayout,
        line_token: &str,
        glyph: &str,
    ) {
        let line = layout
            .lines
            .iter()
            .find(|line| line.styled.text.contains(line_token))
            .unwrap_or_else(|| panic!("rendered layout is missing line token {line_token:?}"));
        let glyph_byte = line.styled.text.find(glyph).unwrap_or_else(|| {
            panic!(
                "line for {line_token:?} is missing generated glyph {glyph:?}: {:?}",
                line.styled.text
            )
        });
        let column = text_width(&line.styled.text[..glyph_byte]);
        let atom = line
            .atoms
            .iter()
            .find(|atom| atom.columns.start <= column && atom.columns.end > column)
            .unwrap_or_else(|| panic!("generated glyph {glyph:?} has no display atom"));
        assert_eq!(
            atom.source, None,
            "generated glyph {glyph:?} beside {line_token:?} must stay outside payload parity"
        );
    }
}

#[cfg(test)]
#[path = "tests/blocks.rs"]
mod block_contract_tests;

#[cfg(test)]
#[path = "tests/goldens.rs"]
mod golden_contract_tests;
