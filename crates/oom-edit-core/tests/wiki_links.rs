//! Wiki syntax and exact local-link activation through the public session.

use oom_edit_core::{EditorSession, Effect, KeyCode, KeyCodeKind, KeyInput, Modifiers};

fn enter() -> KeyInput {
    KeyInput {
        code: KeyCode {
            kind: KeyCodeKind::Enter,
        },
        mods: Modifiers::default(),
    }
}

#[test]
fn wiki_labels_share_standard_link_index_and_exact_source_atoms() {
    let source = "[[note]] and [[other|同じ]] and [同じ](third.md)\n";
    let mut session = EditorSession::from_text(source);
    let layout = session.render_layout(16);
    assert_eq!(
        layout
            .link_index
            .iter()
            .map(|(_, dest)| dest.as_str())
            .collect::<Vec<_>>(),
        ["note", "other", "third.md"]
    );
    assert!(!layout
        .lines
        .iter()
        .any(|row| row.styled.text.contains("[[")));
    for (start, label) in source.match_indices("同じ") {
        let owned = layout
            .lines
            .iter()
            .flat_map(|row| &row.atoms)
            .filter_map(|atom| atom.source.as_ref())
            .filter(|span| start <= span.start && span.end <= start + label.len())
            .map(|span| &source[span.clone()])
            .collect::<String>();
        assert_eq!(owned, label);
    }
}

#[test]
fn wiki_aliases_in_tables_keep_destinations_and_source_bytes() {
    let source = "| Note |\n|---|\n| [[note\\|同じ]] and [plain](other.md) |\n";
    let mut session = EditorSession::from_text(source);
    let layout = session.render_layout(60);
    assert_eq!(
        layout
            .link_index
            .iter()
            .map(|(_, dest)| dest.as_str())
            .collect::<Vec<_>>(),
        ["note", "other.md"]
    );
    let start = source.find("同じ").unwrap();
    assert!(layout
        .lines
        .iter()
        .flat_map(|row| &row.atoms)
        .any(|atom| atom.source.as_ref().is_some_and(|span| span.start == start)));
}

#[test]
fn code_and_escaped_wiki_openers_remain_literal() {
    let source = "`[[code]]` and \\[\\[escaped]]\n\n```text\n[[fenced]]\n```\n";
    let mut session = EditorSession::from_text(source);
    assert!(session.render_layout(80).link_index.is_empty());
    session
        .jump_to_offset(source.find("code").unwrap())
        .unwrap();
    assert!(session
        .handle_key(enter())
        .iter()
        .all(|effect| !format!("{effect:?}").contains("FollowLink")));
}

#[test]
fn wiki_plain_clipboard_uses_the_rendered_label() {
    let copied =
        oom_edit_core::ClipboardContent::from_markdown("[[note|Label]] and `[[code]]`".into());
    assert_eq!(copied.plain_text(), "Label and [[code]]");
}

#[test]
fn wiki_empty_aliases_do_not_duplicate_following_events() {
    let source = format!("{}unique tail", "[[note|]] ".repeat(6));
    let mut session = EditorSession::from_text(&source);
    let layout = session.render_layout(80);
    assert_eq!(layout.link_index.len(), 6);
    assert_eq!(
        layout
            .lines
            .iter()
            .map(|row| row.styled.text.matches("unique tail").count())
            .sum::<usize>(),
        1
    );
}

#[test]
fn wiki_follow_enter_consumes_its_count() {
    let mut session = EditorSession::from_text("[link](https://example.com)\n\none\n\ntwo\n");
    session.render_layout(80);
    for kind in [
        KeyCodeKind::Char('2'),
        KeyCodeKind::Enter,
        KeyCodeKind::Char('j'),
    ] {
        session.handle_key(KeyInput {
            code: KeyCode { kind },
            mods: Modifiers::default(),
        });
    }
    assert_eq!(session.rendered_cursor_line(), 1);
}

#[test]
fn wiki_heading_lookup_works_before_the_first_render() {
    let mut session = EditorSession::from_text("# Intro\n");
    assert_eq!(
        session.jump_to_heading("intro"),
        Some(vec![Effect::CursorMoved])
    );
}

#[test]
fn wiki_heading_ids_are_unique_across_duplicate_and_authored_suffixes() {
    let mut session = EditorSession::from_text("# Intro\n\n# Intro\n\n# Intro-1\n");
    session.render_layout(80);
    assert!(session.jump_to_heading("intro-1-1").is_some());
    assert_eq!(session.cursor().0, 4);
    assert!(session.jump_to_heading("intro-1").is_some());
    assert_eq!(session.cursor().0, 2);
}

#[test]
fn enter_activates_the_exact_wiki_or_standard_label_in_any_container() {
    for (source, label, target, fragment) in [
        ("[[one|First]] [[two|Second]]", "Second", "two.md", None),
        ("# [[dir/界|Heading]]", "Heading", "dir/界.md", None),
        (
            "[[note.txt|Existing extension]]",
            "Existing",
            "note.txt",
            None,
        ),
        (
            "[long label which wraps onto multiple rows](a%20b.md#some-heading)",
            "multiple",
            "a b.md",
            Some("some-heading"),
        ),
        (
            "| Note |\n|---|\n| [[note\\|Table label]] |",
            "Table",
            "note.md",
            None,
        ),
        ("> - [[../note|Nested]]", "Nested", "../note.md", None),
    ] {
        let mut session = EditorSession::from_text(source);
        session.render_layout(16);
        session.jump_to_offset(source.find(label).unwrap()).unwrap();
        assert_eq!(
            session.handle_key(enter()),
            vec![Effect::FollowLinkRequested {
                path: target.into(),
                fragment: fragment.map(str::to_owned),
            }],
            "{source}"
        );
    }
}

#[test]
fn enter_on_a_local_heading_fragment_moves_without_opening_a_tab() {
    let source = "[jump](#some-heading)\n\n## Some *heading*\nbody\n";
    let mut session = EditorSession::from_text(source);
    session.render_layout(40);
    session
        .jump_to_offset(source.find("jump").unwrap())
        .unwrap();
    assert_eq!(session.handle_key(enter()), vec![Effect::CursorMoved]);
    assert_eq!(session.cursor().0, 2);
}

#[test]
fn wiki_incremental_edits_undo_and_wrap_match_fresh_rendering() {
    let source = "# Notes\n\n[[one|Same label]] [[two|Same label]]\n\nTail\n";
    let mut session = EditorSession::from_text(source);
    session.render_layout(20);
    session.jump_to_offset(source.find("two").unwrap()).unwrap();
    // Source Insert can edit destinations that are hidden by rendered labels.
    session.handle_key(KeyInput {
        code: KeyCode {
            kind: KeyCodeKind::Char('i'),
        },
        mods: Modifiers::default(),
    });
    session.insert_paste("new-");
    session.handle_key(KeyInput {
        code: KeyCode {
            kind: KeyCodeKind::Esc,
        },
        mods: Modifiers::default(),
    });
    for width in [12, 80] {
        let actual = session.render_layout(width).clone();
        let mut fresh = EditorSession::from_text(&session.document());
        assert_eq!(actual, *fresh.render_layout(width));
    }
    session.handle_key(KeyInput {
        code: KeyCode {
            kind: KeyCodeKind::Char('u'),
        },
        mods: Modifiers::default(),
    });
    assert_eq!(session.document(), source);
}

proptest::proptest! {
    #[test]
    fn wiki_repeated_unicode_labels_keep_byte_exact_ownership(label in "[a-zé界]{1,12}", width in 8u16..80) {
        let source = format!("[[one|{label}]] [[two|{label}]]");
        let mut session = EditorSession::from_text(&source);
        let layout = session.render_layout(width);
        for start in [6, source.find("[[two|").unwrap() + 6] {
            let owned = layout.lines.iter().flat_map(|row| &row.atoms).filter_map(|atom| atom.source.as_ref())
                .filter(|span| start <= span.start && span.end <= start + label.len())
                .map(|span| &source[span.clone()]).collect::<String>();
            proptest::prop_assert_eq!(&owned, &label);
        }
    }
}
