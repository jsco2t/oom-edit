//! Link identity comes from parser leaves, never display text or row styling.

use crate::rendered::{Block, BlockKind, Inline};

fn children(inline: &Inline) -> Option<&[Inline]> {
    match inline {
        Inline::Emph(items) | Inline::Strong(items) | Inline::Strike(items) => Some(items),
        Inline::Link { text, .. } => Some(text),
        Inline::Image { alt, .. } => Some(alt),
        _ => None,
    }
}

fn owns(inlines: &[Inline], offset: usize) -> bool {
    inlines.iter().any(|inline| match inline {
        Inline::Text(leaf)
        | Inline::Code(leaf)
        | Inline::SoftBreak(leaf)
        | Inline::HardBreak(leaf)
        | Inline::FootnoteRef(leaf)
        | Inline::Html(leaf) => leaf.atoms.iter().any(|atom| atom.source.contains(&offset)),
        _ => children(inline).is_some_and(|items| owns(items, offset)),
    })
}

fn inline_link(inlines: &[Inline], offset: usize) -> Option<(&str, bool)> {
    for inline in inlines {
        if let Inline::Link { text, dest, wiki } = inline {
            if owns(text, offset) {
                return Some((dest, *wiki));
            }
        } else if let Some(items) = children(inline) {
            if let Some(found) = inline_link(items, offset) {
                return Some(found);
            }
        }
    }
    None
}

pub(super) fn at_source(blocks: &[Block], offset: usize) -> Option<(&str, bool)> {
    for block in blocks.iter().filter(|block| block.span.contains(&offset)) {
        let found = match &block.kind {
            BlockKind::Heading { inlines, .. } | BlockKind::Paragraph { inlines } => {
                inline_link(inlines, offset)
            }
            BlockKind::BlockQuote { children } | BlockKind::FootnoteDef { children, .. } => {
                at_source(children, offset)
            }
            BlockKind::List { items, .. } => items
                .iter()
                .find_map(|item| at_source(&item.children, offset)),
            BlockKind::Table { header, rows, .. } => header
                .iter()
                .chain(rows.iter().flatten())
                .find_map(|cell| inline_link(cell, offset)),
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

fn plain(inlines: &[Inline], output: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text(leaf) | Inline::Code(leaf) | Inline::FootnoteRef(leaf) => {
                output.push_str(&leaf.text)
            }
            Inline::SoftBreak(_) | Inline::HardBreak(_) => output.push(' '),
            _ => {
                if let Some(items) = children(inline) {
                    plain(items, output);
                }
            }
        }
    }
}

fn slug(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter_map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-') {
                Some(ch)
            } else if ch.is_whitespace() {
                Some('-')
            } else {
                None
            }
        })
        .collect()
}

pub(super) fn heading(blocks: &[Block], fragment: &str) -> Option<usize> {
    fn visit(
        blocks: &[Block],
        next: &mut std::collections::HashMap<String, usize>,
        used: &mut std::collections::HashSet<String>,
        headings: &mut Vec<(String, String, usize)>,
    ) {
        for block in blocks {
            match &block.kind {
                BlockKind::Heading { inlines, .. } => {
                    let mut text = String::new();
                    plain(inlines, &mut text);
                    let base = slug(&text);
                    let suffix = next.entry(base.clone()).or_default();
                    let id = loop {
                        let candidate = if *suffix == 0 {
                            base.clone()
                        } else {
                            format!("{base}-{suffix}")
                        };
                        *suffix += 1;
                        if used.insert(candidate.clone()) {
                            break candidate;
                        }
                    };
                    headings.push((id, text, block.span.start));
                }
                BlockKind::BlockQuote { children } | BlockKind::FootnoteDef { children, .. } => {
                    visit(children, next, used, headings)
                }
                BlockKind::List { items, .. } => {
                    for item in items {
                        visit(&item.children, next, used, headings);
                    }
                }
                _ => {}
            }
        }
    }
    let mut headings = Vec::new();
    visit(
        blocks,
        &mut std::collections::HashMap::new(),
        &mut std::collections::HashSet::new(),
        &mut headings,
    );
    headings
        .iter()
        .find(|(id, _, _)| id == fragment)
        .or_else(|| {
            headings
                .iter()
                .find(|(_, text, _)| fragment.eq_ignore_ascii_case(text.trim()))
        })
        .map(|(_, _, offset)| *offset)
}

pub(super) fn decode(value: &str) -> Option<String> {
    let mut result = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hi = (bytes.next()? as char).to_digit(16)?;
            let lo = (bytes.next()? as char).to_digit(16)?;
            result.push((hi * 16 + lo) as u8);
        } else {
            result.push(byte);
        }
    }
    String::from_utf8(result)
        .ok()
        .filter(|value| !value.chars().any(char::is_control))
}
