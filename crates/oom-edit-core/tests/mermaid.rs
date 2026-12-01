//! Diagram rendering, source editing and opaque selection contracts.

use oom_edit_core::{
    EditorSession, Effect, KeyCode, KeyCodeKind, KeyInput, Mode, Modifiers, RenderedLineRole,
    Viewport,
};

fn key(kind: KeyCodeKind) -> KeyInput {
    KeyInput {
        code: KeyCode { kind },
        mods: Modifiers::default(),
    }
}
fn ch(session: &mut EditorSession, value: char) -> Vec<Effect> {
    session.handle_key(key(KeyCodeKind::Char(value)))
}
fn diagram(session: &mut EditorSession, width: u16) -> String {
    session
        .render_layout(width)
        .lines
        .iter()
        .map(|row| row.styled.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

const SIMPLE: &str = "```mermaid\nflowchart LR\n  A[Alpha] --> B[Beta]\n```\n";

#[test]
fn mermaid_renders_boxes_in_normal_and_all_select_shapes_but_source_in_insert() {
    for shape in ['v', 'V', '\u{16}'] {
        let mut session = EditorSession::from_text(SIMPLE);
        let normal = diagram(&mut session, 80);
        assert!(normal.contains('┌') || normal.contains('╭'), "{normal}");
        assert!(!normal.contains("flowchart LR"));
        if shape == '\u{16}' {
            session.handle_key(KeyInput {
                code: KeyCode {
                    kind: KeyCodeKind::Char('v'),
                },
                mods: Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                },
            });
        } else {
            ch(&mut session, shape);
        }
        assert_eq!(session.mode(), Mode::Select);
        assert_eq!(diagram(&mut session, 80), normal);
        session.handle_key(key(KeyCodeKind::Esc));
        ch(&mut session, 'i');
        assert_eq!(session.mode(), Mode::Insert);
        let frame = session.render_source(Viewport {
            top_line: 0,
            height: 8,
            width: 80,
            wrap: false,
            left_col: 0,
            skip_rows: 0,
        });
        assert!(frame.lines.iter().any(|line| line.text == "flowchart LR"));
        assert_eq!(session.document(), SIMPLE);
    }
}

#[test]
fn mermaid_notebook_flowchart_and_sequence_render_real_labels_and_edges() {
    let notebook = include_str!("../../../patches/boxmaid/tests/fixtures/infiniband.mmd");
    for (body, labels) in [
        (notebook, vec!["Node A", "Node B", "InfiniBand"]),
        (
            "sequenceDiagram\nparticipant Alice\nparticipant Bob\nAlice->>Bob: Hello\n",
            vec!["Alice", "Bob", "Hello"],
        ),
    ] {
        let mut session = EditorSession::from_text(&format!("```mermaid\n{body}\n```\n"));
        let rendered = diagram(&mut session, 100);
        for label in labels {
            assert!(rendered.contains(label), "{rendered}");
        }
        assert!(!rendered.contains("subgraph"));
        assert!(session
            .render_layout(100)
            .lines
            .iter()
            .filter(|row| row.role == RenderedLineRole::CodeFence)
            .flat_map(|row| &row.atoms)
            .all(|atom| atom.source.is_none()));
    }
}

#[test]
fn mermaid_literal_payload_handles_containers_tildes_crlf_and_open_drafts() {
    for source in [
        "> ~~~mermaid\n> flowchart LR\n> A[Alpha] --> B[Beta]\n> ~~~\n",
        "- ```mermaid extra\n  flowchart LR\n  A[Alpha] --> B[Beta]\n  ```\n",
        "```   mermaid  extra\r\nflowchart LR\r\nA[Alpha] --> B[Beta]\r\n```\r\n",
        "```mermaid\nflowchart LR\nA[Alpha] --> B[Beta]\n",
    ] {
        let mut session = EditorSession::from_text(source);
        let output = diagram(&mut session, 100);
        assert!(
            output.contains("Alpha") && output.contains("Beta"),
            "{output}"
        );
        assert!(!output.contains("flowchart"), "{output}");
    }
}

#[test]
fn mermaid_fallback_preserves_readable_source_and_explains_failure() {
    for source in [
        "```mermaid\nnotADiagram\nkeep this\n```\n",
        "```mermaid\npacket-beta\n0-1000000000: \"huge\"\n```\n",
        "```mermaid\n```\n",
    ] {
        let mut session = EditorSession::from_text(source);
        let output = diagram(&mut session, 80);
        assert!(output.contains("Mermaid:"), "{output}");
        assert!(output.contains("```mermaid"));
        assert_eq!(session.document(), source);
    }
    let mut session = EditorSession::from_text(SIMPLE);
    let output = diagram(&mut session, 4);
    assert!(output.contains("Mermaid:"));
    assert!(output.contains("flowchart"));
}

#[test]
fn mermaid_same_length_edits_undo_redo_and_resize_match_fresh() {
    let mut session = EditorSession::from_text(SIMPLE);
    session.rendered_viewport(80, 0, 10);
    ch(&mut session, 'i');
    session
        .jump_to_offset(SIMPLE.find("Alpha").unwrap())
        .unwrap();
    session.handle_key(key(KeyCodeKind::Delete));
    ch(&mut session, 'O');
    session.handle_key(key(KeyCodeKind::Esc));
    assert!(diagram(&mut session, 80).contains("Olpha"));
    for action in [
        None,
        Some(key(KeyCodeKind::Char('u'))),
        Some(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Char('r'),
            },
            mods: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        }),
    ] {
        if let Some(action) = action {
            session.handle_key(action);
        }
        for width in [80, 35, 100] {
            let actual = session.render_layout(width).clone();
            let mut fresh = EditorSession::from_text(&session.document());
            assert_eq!(actual, *fresh.render_layout(width));
        }
    }
}

fn goto_row(session: &mut EditorSession, row: usize) {
    for _ in 0..500 {
        if session.rendered_cursor_line() == row {
            return;
        }
        ch(
            session,
            if session.rendered_cursor_line() < row {
                'j'
            } else {
                'k'
            },
        );
    }
    panic!("could not reach diagram row {row}");
}

#[test]
fn mermaid_line_yank_delete_and_change_treat_the_picture_as_one_fence() {
    let source = format!("before\n\n{SIMPLE}\nafter\n");
    for retained in [false, true] {
        for operator in ['y', 'd', 'c'] {
            let mut session = EditorSession::from_text(&source);
            let first = session
                .render_layout(80)
                .lines
                .iter()
                .position(|row| row.role == RenderedLineRole::CodeFence)
                .unwrap();
            if retained {
                session.rendered_viewport(80, 0, 100);
            }
            goto_row(&mut session, first + 1);
            ch(&mut session, 'V');
            assert_eq!(
                session.rendered_selection().unwrap().source_ranges,
                vec![8..8 + SIMPLE.len()]
            );
            let effects = ch(&mut session, operator);
            if operator == 'y' {
                let copied = effects
                    .iter()
                    .find_map(|effect| match effect {
                        Effect::ClipboardWrite(value) => Some(value.markdown()),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(copied, SIMPLE, "retained={retained}");
            }
            if operator == 'y' {
                assert_eq!(session.document(), source);
            } else {
                assert_eq!(session.document(), "before\n\n\nafter\n");
                if operator == 'c' {
                    session.handle_key(key(KeyCodeKind::Esc));
                }
                ch(&mut session, 'u');
                assert_eq!(session.document(), source);
            }
        }
    }
}

#[test]
fn mermaid_partial_character_and_block_selection_cannot_modify_hidden_syntax() {
    for block in [false, true] {
        for operator in ['y', 'd', 'c'] {
            let mut session = EditorSession::from_text(SIMPLE);
            session.render_layout(80);
            goto_row(&mut session, 1);
            session.handle_key(KeyInput {
                code: KeyCode {
                    kind: KeyCodeKind::Char('v'),
                },
                mods: Modifiers {
                    ctrl: block,
                    ..Modifiers::default()
                },
            });
            ch(&mut session, 'l');
            ch(&mut session, operator);
            assert_eq!(
                session.document(),
                SIMPLE,
                "operator={operator}, block={block}"
            );
        }
    }
}

#[test]
fn mermaid_partial_mixed_character_selection_never_yanks_unselected_fence() {
    let source = format!("before\n\n{SIMPLE}\nafter\n");
    let mut session = EditorSession::from_text(&source);
    let first = session
        .render_layout(80)
        .lines
        .iter()
        .position(|row| row.role == RenderedLineRole::CodeFence)
        .unwrap();
    ch(&mut session, 'v');
    for _ in 0..first + 1 {
        ch(&mut session, 'j');
    }
    let effects = ch(&mut session, 'y');
    let copied = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::ClipboardWrite(value) => Some(value.markdown()),
            _ => None,
        })
        .unwrap();
    assert!(
        !copied.contains("mermaid"),
        "partial picture must not own the fence: {copied}"
    );
    assert_eq!(session.document(), source);
}

#[test]
fn mermaid_unicode_labels_fit_editor_cells_and_language_changes_rebuild() {
    let source = "```mermaid\nflowchart LR\nA[界 é 👩‍💻] --> B[界 é 👩‍💻]\n```\n";
    let mut session = EditorSession::from_text(source);
    let rendered = diagram(&mut session, 80);
    assert!(!rendered.contains("flowchart"), "{rendered}");
    for line in &session.render_layout(80).lines {
        assert!(unicode_width::UnicodeWidthStr::width(line.styled.text.as_str()) <= 80);
        assert!(line.atoms.iter().all(|atom| atom.source.is_none()));
    }
    ch(&mut session, 'i');
    session.jump_to_offset(3).unwrap();
    for _ in 0..7 {
        session.handle_key(key(KeyCodeKind::Delete));
    }
    session.insert_paste("text");
    session.handle_key(key(KeyCodeKind::Esc));
    assert!(diagram(&mut session, 80).contains("flowchart LR"));
    ch(&mut session, 'u');
    assert_eq!(session.document(), source);
    assert_eq!(diagram(&mut session, 80), rendered);
}

#[test]
fn mermaid_adjacent_prose_yank_does_not_include_an_unselected_picture() {
    let source = "- ```mermaid\n  flowchart LR\n  A[Alpha] --> B[Beta]\n  ```\n  after\n";
    let mut session = EditorSession::from_text(source);
    let row = session
        .render_layout(80)
        .lines
        .iter()
        .position(|line| line.styled.text.contains("after"))
        .unwrap();
    goto_row(&mut session, row);
    ch(&mut session, 'V');
    let effects = ch(&mut session, 'y');
    let copied = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::ClipboardWrite(value) => Some(value.markdown()),
            _ => None,
        })
        .unwrap();
    assert_eq!(copied, "  after\n");
}

#[test]
fn mermaid_pointer_uses_fence_identity_without_claiming_source_atoms() {
    let source = format!("before\n\n{SIMPLE}\nafter\n");
    let mut session = EditorSession::from_text(&source);
    let row = session
        .render_layout(80)
        .lines
        .iter()
        .position(|line| line.role == RenderedLineRole::CodeFence)
        .unwrap()
        + 1;
    session.move_to_rendered_point(oom_edit_core::RenderedPoint { row, column: 2 });
    assert_eq!(session.rendered_cursor_line(), row);
    ch(&mut session, 'i');
    assert_eq!(session.cursor().0, 2);
    assert_eq!(session.document(), source);
}

#[test]
fn mermaid_emoji_geometry_is_aligned_or_has_an_explicit_source_fallback() {
    for label in ["❤️", "1️⃣", "لا"] {
        let mut session = EditorSession::from_text(&format!(
            "```mermaid\nflowchart LR\nA[{label}] --> B[{label}]\n```\n"
        ));
        let output = diagram(&mut session, 80);
        if !output.contains("Mermaid:") {
            let widths: Vec<_> = output
                .lines()
                .map(unicode_width::UnicodeWidthStr::width)
                .collect();
            assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{output}");
        }
    }
}
