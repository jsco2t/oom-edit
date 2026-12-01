//! Downstream-style guards for the curated root facade.

use oom_edit_core::{
    analyze_markdown, AnalysisDiagnostic, AnalysisHeading, ClipboardContent, ClipboardError,
    ClipboardSink, CommandHistory, DecorationKind, Diagnostic, DiagnosticDecorationRow,
    DiagnosticProvider, DiagnosticSeverity, DiskDecisionError, DiskHint, DiskIoError,
    DiskIoErrorKind, DiskState, DiskVersion, EditorSession, Effect, FmError, FrontMatter,
    JumpTarget, KeyCode, KeyCodeKind, KeyInput, LineEnding, LineKind, MarkdownAnalysis, Mode,
    Modifiers, Num, OpenError, PositionError, RecordingClipboardSink, ReloadError, RenderedLayout,
    RenderedLine, RenderedLineRole, RenderedPoint, RenderedSearch, RenderedSelection,
    RenderedSelectionRow, RenderedSourceAtom, RenderedViewportFrame, RetargetError, SaveError,
    SearchDirection, SelectionShape, SemanticStyle, Severity, SourceDecoration, SourceFrame, Span,
    StyledLine, TargetKind, TextPosition, Value, Viewport,
};
use std::path::Path;

fn public_use_declarations(source: &str) -> Vec<String> {
    let mut declarations = Vec::new();
    let mut current = String::new();

    for line in source.lines() {
        let trimmed = line.trim();
        if current.is_empty() {
            if !trimmed.starts_with("pub use ") {
                continue;
            }
            current.push_str(trimmed);
        } else {
            current.push(' ');
            current.push_str(trimmed);
        }

        if trimmed.ends_with(';') {
            declarations.push(std::mem::take(&mut current));
        }
    }

    assert!(current.is_empty(), "unterminated pub use declaration");
    declarations
}

fn assert_no_exported_macros(path: &Path) {
    for entry in std::fs::read_dir(path).expect("core source directory should be readable") {
        let path = entry.expect("core source entry should be readable").path();
        if path.is_dir() {
            assert_no_exported_macros(&path);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            let source =
                std::fs::read_to_string(&path).expect("core Rust source should be readable");
            let compact_source: String = source.split_whitespace().collect();
            assert!(
                !compact_source.contains("#[macro_export"),
                "exported macro bypasses the curated crate-root facade: {}",
                path.display()
            );
        }
    }
}

#[test]
fn search_prompt_cursor_is_a_prefixed_utf8_byte_boundary() {
    let mut session = EditorSession::from_text("plain");
    session.render_layout(40);
    let send = |session: &mut EditorSession, kind| {
        session.handle_key(KeyInput {
            code: KeyCode { kind },
            mods: Modifiers::default(),
        });
    };
    assert_eq!(session.rendered_search_prompt_cursor(), None);
    for c in "/a界é".chars() {
        send(&mut session, KeyCodeKind::Char(c));
        let prompt = session.rendered_search_prompt().unwrap();
        assert_eq!(session.rendered_search_prompt_cursor(), Some(prompt.len()));
    }
    send(&mut session, KeyCodeKind::Left);
    assert_eq!(session.rendered_search_prompt_cursor(), Some(5));
    send(&mut session, KeyCodeKind::Left);
    assert_eq!(session.rendered_search_prompt_cursor(), Some(2));
    send(&mut session, KeyCodeKind::Enter);
    assert_eq!(session.rendered_search_prompt_cursor(), None);
    send(&mut session, KeyCodeKind::Char('/'));
    send(&mut session, KeyCodeKind::Esc);
    assert_eq!(session.rendered_search_prompt_cursor(), None);
}

#[test]
fn public_facade_types_are_available_at_crate_root() {
    let mut session = EditorSession::from_text("# root\n");
    let _: Vec<Effect> = session.open_command_prompt("wq");
    let _: Vec<Effect> = session.insert_default_front_matter();
    session.set_command_history(CommandHistory::new());
    let _: Result<EditorSession, OpenError> = EditorSession::open_existing(Path::new("/missing"));
    let _: Effect = Effect::ReloadCurrentRequested { force: true };
    let _: Effect = Effect::ReloadAllRequested;
    let _: Effect = Effect::FollowLinkRequested {
        path: "note.md".into(),
        fragment: None,
    };
    let _: Option<Vec<Effect>> = session.jump_to_heading("root");
    let _: Mode = session.mode();
    let _: fn(&EditorSession) -> Option<usize> = EditorSession::rendered_search_prompt_cursor;
    let _: fn(&EditorSession) -> Option<oom_edit_core::SearchStatus> = EditorSession::search_status;
    let _: fn(&mut EditorSession) = EditorSession::clear_search;
    let _: fn(&mut EditorSession, u16, bool) = EditorSession::set_source_viewport;
    let _: fn(&EditorSession) -> bool = EditorSession::has_pending_input;
    let _: fn(&mut EditorSession) = EditorSession::clear_pending_input;
    let _: fn(&mut EditorSession, KeyInput, std::time::Duration) -> Vec<Effect> =
        EditorSession::handle_key_at;
    let _: &FrontMatter = session.front_matter();
    let _: LineEnding = session.line_ending();
    let _: DiskState = session.disk_state();
    let _: DiskHint = session.disk_hint();
    let _: fn(
        &EditorSession,
        &std::path::Path,
        &DiskVersion,
    ) -> Result<oom_edit_core::RetargetPreparation, RetargetError> =
        EditorSession::prepare_retarget;
    let _: fn(
        &EditorSession,
        &oom_edit_core::RetargetPreparation,
    ) -> Result<oom_edit_core::RetargetBinding, RetargetError> = EditorSession::validate_retarget;
    let _: fn(&mut EditorSession, oom_edit_core::RetargetBinding) -> Result<(), RetargetError> =
        EditorSession::commit_retarget;
    let _: fn(&mut EditorSession, Option<&std::path::Path>, &DiskVersion) -> Result<(), SaveError> =
        EditorSession::save_if_version;
    let _ =
        std::any::TypeId::of::<(oom_edit_core::SaveBoundary, dyn oom_edit_core::SaveObserver)>();
    let _: MarkdownAnalysis<'_> = analyze_markdown("# facade\n");
    let _: RenderedPoint = session.rendered_cursor();
    let _: &RenderedLayout = session.render_layout(20);
    let _: RenderedViewportFrame = session.rendered_viewport(20, 0, 8);
    let _: Option<RenderedSelection> = session.rendered_selection();
    let selection_row = RenderedSelectionRow {
        row: 0,
        columns: vec![0..1, 2..3],
        source_ranges: vec![0..1, 2..3],
    };
    assert_eq!(selection_row.columns.len(), 2);
    let _: RenderedLineRole = RenderedLineRole::CodeFence;
    let _: SourceFrame = session.render_source(Viewport {
        top_line: 0,
        height: 2,
        width: 20,
        wrap: true,
        left_col: 0,
        skip_rows: 0,
    });
    let _: usize = session.source_display_column(0, 1);
    let _: usize = session.source_column_at_display(0, 1);
    let _: Option<usize> = session.source_offset_at_viewport_cell(
        Viewport {
            top_line: 0,
            height: 2,
            width: 20,
            wrap: true,
            left_col: 0,
            skip_rows: 0,
        },
        0,
        0,
    );
    let _: Vec<Effect> = session.move_to_rendered_point(RenderedPoint { row: 0, column: 0 });
    let _: Vec<Effect> = session.select_rendered_points(
        RenderedPoint { row: 0, column: 0 },
        RenderedPoint { row: 0, column: 1 },
    );
    let _: Result<Vec<Effect>, PositionError> = session.select_source_offsets(0, 1, 20);

    let mut clipboard = RecordingClipboardSink::default();
    ClipboardSink::copy(&mut clipboard, "root").unwrap();

    let content = ClipboardContent::from_markdown("`root`".to_string());
    assert_eq!(content.markdown(), "`root`");
    assert_eq!(content.plain_text(), "root");

    let _nameable = std::any::TypeId::of::<(
        AnalysisDiagnostic,
        AnalysisHeading,
        ClipboardContent,
        ClipboardError,
        CommandHistory,
        DecorationKind,
        Diagnostic,
        DiagnosticDecorationRow,
        DiagnosticProvider,
        DiagnosticSeverity,
        DiskDecisionError,
        DiskIoError,
        DiskIoErrorKind,
        DiskVersion,
        Effect,
        FmError,
        JumpTarget,
        KeyCode,
        KeyCodeKind,
        KeyInput,
        LineKind,
        MarkdownAnalysis<'static>,
        Modifiers,
        Num,
        OpenError,
        PositionError,
        ReloadError,
        RetargetError,
        RenderedLine,
        RenderedLineRole,
        RenderedSearch,
        RenderedSelectionRow,
        RenderedSourceAtom,
        RenderedViewportFrame,
        SaveError,
        SearchDirection,
        SelectionShape,
        SemanticStyle,
        Severity,
        SourceDecoration,
        Span,
        StyledLine,
        TargetKind,
        TextPosition,
        Value,
    )>();
}

#[test]
fn public_facade_remains_curated_without_partial_spell_reexports() {
    let source = include_str!("../src/lib.rs");
    let declarations = public_use_declarations(source);
    assert_eq!(
        declarations,
        [
            "pub use analysis::{analyze_markdown, AnalysisDiagnostic, AnalysisHeading, MarkdownAnalysis};",
            "pub use clipboard::{ClipboardContent, ClipboardError, ClipboardSink, RecordingClipboardSink};",
            "pub use document::{ DiskHint, DiskIoError, DiskIoErrorKind, DiskState, DiskVersion, LineEnding, RetargetBinding, RetargetPreparation, };",
            "pub use document::{SaveBoundary, SaveObserver};",
            "pub use error::{DiskDecisionError, FmError, OpenError, ReloadError, RetargetError, SaveError};",
            "pub use frontmatter::{FrontMatter, Num, Value};",
            "pub use input::{KeyCode, KeyCodeKind, KeyInput, Modifiers};",
            "pub use session::{CommandHistory, EditorSession, SearchStatus};",
            "pub use session::{Effect, Mode, Severity, Viewport};",
            "pub use spell::{ DecorationKind, Diagnostic, DiagnosticDecorationRow, DiagnosticProvider, DiagnosticSeverity, PositionError, TextPosition, };",
            "pub use style::{ JumpTarget, LineKind, RenderedLayout, RenderedLine, RenderedLineRole, RenderedPoint, RenderedSearch, RenderedSelection, RenderedSelectionRow, RenderedSourceAtom, RenderedViewportFrame, SearchDirection, SelectionShape, SemanticStyle, SourceDecoration, SourceFrame, Span, StyledLine, TargetKind, };",
        ],
        "crate-root facade changed; update the API contract and this guard together"
    );

    let unexpected_public_items: Vec<_> = source
        .lines()
        .filter(|line| line.starts_with("pub ") && !line.starts_with("pub use "))
        .collect();
    assert!(
        unexpected_public_items.is_empty(),
        "crate-root facade must consist only of the curated re-exports: {unexpected_public_items:?}"
    );
    assert_no_exported_macros(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path());
    assert!(!source.contains("pub use oom_spell"));
    assert!(include_str!("../src/session.rs").contains("pub fn diagnostic_decoration_rows"));
}

#[test]
fn implementation_modules_are_not_public() {
    let lib = include_str!("../src/lib.rs");
    for module in [
        "document",
        "frontmatter",
        "rendered",
        "session",
        "spell",
        "style",
        "syntax",
        "vim",
    ] {
        assert!(!lib.contains(&format!("pub mod {module};")));
    }
    assert!(!lib.contains("pub use syntax::Highlighter"));
}

#[test]
fn malformed_front_matter_exposes_stable_owned_error() {
    let session = EditorSession::from_text("---\ninvalid: [\n---\n");
    let FrontMatter::Yaml(Err(error)) = session.front_matter() else {
        panic!("expected malformed YAML diagnostic");
    };
    assert!(!error.message().is_empty());
    assert!(error.to_string().starts_with("front matter parse error:"));
}

#[test]
fn front_matter_error_does_not_export_gray_matter() {
    let error_source = include_str!("../src/error.rs");
    assert!(!error_source.contains("pub gray_matter"));
    assert!(!error_source.contains("impl From<gray_matter"));
}

#[test]
fn insert_end_is_after_the_last_scalar_so_enter_does_not_carry_trailing_spaces() {
    use oom_edit_core::{EditorSession, KeyCode, KeyCodeKind, KeyInput, Modifiers};
    let key = |kind| KeyInput {
        code: KeyCode { kind },
        mods: Modifiers::default(),
    };
    for text in ["A sentence.", "A sentence. ", "A sentence.  ", "café 界 "] {
        let mut session = EditorSession::from_text(text);
        session.render_layout(80);
        session.handle_key(key(KeyCodeKind::Char('i')));
        session.handle_key(key(KeyCodeKind::End));
        assert_eq!(session.cursor(), (0, text.chars().count()), "{text:?}");
        for count in 1..=2 {
            session.handle_key(key(KeyCodeKind::Enter));
            assert_eq!(session.document(), format!("{text}{}", "\n".repeat(count)));
            assert_eq!(session.cursor(), (count, 0));
        }
    }
}

#[test]
fn insert_end_then_two_enters_does_not_turn_a_trailing_space_into_indentation() {
    use oom_edit_core::{EditorSession, KeyCode, KeyCodeKind, KeyInput, Modifiers};
    let mut session = EditorSession::from_text("A sentence. ");
    session.render_layout(80);
    for kind in [
        KeyCodeKind::Char('i'),
        KeyCodeKind::End,
        KeyCodeKind::Enter,
        KeyCodeKind::Enter,
    ] {
        session.handle_key(KeyInput {
            code: KeyCode { kind },
            mods: Modifiers::default(),
        });
    }
    assert_eq!(session.document(), "A sentence. \n\n");
    assert_eq!(session.cursor(), (2, 0));
}
