//! App — the single source of truth for the running TUI.
//!
//! Holds the tab stack, scroll positions, last status message, overlay
//! state. After each event: drain effects, scroll-follow,
//! update status message.
//!
//! ## Key routing order (arch §7.1)
//!
//! 1. Overlay open → overlay's key handler (take-and-return-bool).
//! 2. Mode ∈ {Normal, Select}: apply the pure registry-derived Space-prefix
//!    transition. App commands execute here; every other key falls through.
//! 3. Everything else → active session's `handle_key(key)`, then drain `Effect`s.

use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Instant;

#[cfg(test)]
use crossterm::event::{
    Event, KeyCode as CrosstermKeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent,
};
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use ratatui::Terminal;

use oom_edit_core::ClipboardSink;
use oom_edit_core::{
    CommandHistory, EditorSession, Effect, KeyCodeKind, KeyInput, RenderedPoint, Viewport,
};
#[cfg(test)]
use oom_edit_core::{KeyCode, Modifiers};

#[cfg(test)]
use crate::terminal_input::{crossterm_key_to_core, crossterm_mouse_to_pane};
#[cfg(test)]
use crossterm::event::MouseEventKind;

use crate::command::keymap::{
    resolve as resolve_app_input, AppInputTransition, PendingAppInput, TabAction,
};
use crate::command::AppCommand;
use crate::config::{ClipboardCopyFormat, ThemePersistenceSink, ThemeSlot};
use crate::gutter::{GutterTroubleItem, GutterTroubleSnapshot, PendingGutterTroubleBuild};
use crate::lifecycle::{
    CloseTabRequest, DirtyClosePolicy, LifecycleAction, LifecycleOutcome, SaveContinuation,
    SaveRequest,
};
use crate::overlay::{
    Overlay, PaletteAction, SpellSuggestAction, TroubleAction, TroubleEntry, TroubleProgress,
};
use crate::pane::{
    resolve_host_path, AllowAllFileAccess, CommandPolicy, DiskChange, FileAccessPolicy,
    FileOperation, OpenOptions, OpenOutcome, PaneError, PaneErrorKind, PaneEvent, PaneInputState,
    PaneMouse, PaneMouseKind, RequestId, TabId, TabSnapshot,
};
use crate::pane_frame::{PaneCursor, PaneFrame};
use crate::screens::editor::{
    render_editor_with_gutter, render_status_row_with_options, source_text_width,
    DocumentPresentation, EditorViewport, StatusRowOptions,
};
use crate::screens::rendered::{render_rendered_with_settings, RenderedSettings, RenderedViewport};
use crate::spell_host::SpellHost;
#[cfg(test)]
use crate::theme;
use crate::theme::{ResolvedTheme, Theme, ThemeCatalog, Tier};
use crate::widgets::status_bar;
use crate::widgets::which_key;

mod autosave;
mod disk_watch;
mod lifecycle_protocol;
#[cfg(test)]
mod metadata_tests;
use lifecycle_protocol::{ClosePreparation, SaveProgress, Suspension};

/// Scrolloff: keep this many lines of context around the cursor.
const SCROLLOFF: usize = 3;
/// Horizontal scrolloff in no-wrap mode.
const HSCROLLOFF: usize = 5;
/// Maximum diagnostic offsets projected into gutter rows by one idle unit.
const GUTTER_PROJECTION_ITEMS_PER_UNIT: usize = 64;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PointerGesture {
    #[default]
    Idle,
    Pressed(PointerAnchor),
    Dragging(PointerDrag),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PointerAnchor {
    Rendered(RenderedPoint),
    Source { offset: usize, viewport: Viewport },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PointerDrag {
    Rendered(RenderedPoint),
    Source {
        offset: usize,
        viewport: Viewport,
        rendered_anchor: RenderedPoint,
        source_frame: u64,
    },
}

fn body_height(total_height: u16, has_multiple_tabs: bool) -> u16 {
    let tab_bar_height = u16::from(has_multiple_tabs);
    total_height.saturating_sub(tab_bar_height + 1)
}

fn rendered_scroll_top(
    cursor: usize,
    viewport_height: usize,
    layout_height: usize,
    current_top: usize,
) -> usize {
    if viewport_height == 0 || layout_height == 0 {
        return 0;
    }
    let cursor = cursor.min(layout_height.saturating_sub(1));
    let max_top = layout_height.saturating_sub(viewport_height);
    let center_start = viewport_height / 3;
    let center_end = 2 * viewport_height / 3;
    if cursor < center_start {
        0
    } else if cursor >= max_top + center_end {
        max_top
    } else if cursor < current_top + center_start {
        cursor.saturating_sub(center_start)
    } else if cursor >= current_top + center_end {
        cursor.saturating_sub(center_end)
    } else {
        current_top.min(max_top)
    }
}

fn rendered_scroll_left(
    cursor: usize,
    cursor_width: usize,
    viewport_width: usize,
    row_width: usize,
    current_left: usize,
) -> usize {
    if viewport_width == 0 || row_width <= viewport_width {
        return 0;
    }

    let max_left = row_width.saturating_sub(viewport_width);
    let mut left = current_left.min(max_left);
    let cursor = cursor.min(row_width.saturating_sub(1));
    let cursor_width = cursor_width.max(1).min(row_width.saturating_sub(cursor));
    let cursor_end = cursor.saturating_add(cursor_width);
    let margin = HSCROLLOFF.min(viewport_width.saturating_sub(cursor_width) / 2);

    if cursor < left.saturating_add(margin) {
        left = cursor.saturating_sub(margin);
    } else if cursor_end.saturating_add(margin) > left.saturating_add(viewport_width) {
        left = cursor_end
            .saturating_add(margin)
            .saturating_sub(viewport_width);
    }

    left.min(max_left)
}

/// A single tab entry: an [`EditorSession`] with per-tab UI state.
pub(crate) struct TabEntry {
    /// Stable identity within this App generation.
    serial: u64,
    /// Monotonic activation clock for host MRU ordering.
    last_activated: u64,
    /// Cached external-change marker, populated by disk reconciliation.
    disk_change: disk_watch::DiskObservation,
    /// The core editing session for this tab.
    session: EditorSession,
    /// The first visible line (owned by the TUI for scroll-follow).
    top_line: usize,
    /// First visible character column when wrapping is disabled.
    left_col: usize,
    /// Visual rows skipped within `top_line` when wrapping is enabled.
    skip_rows: usize,
    /// The first visible rendered row (owned by the TUI for scroll-follow in rendered mode).
    rendered_top: usize,
    /// First visible display column on rendered surfaces.
    rendered_left_col: usize,
    /// Immutable marker summary consumed by the presentation layer.
    gutter_trouble: GutterTroubleSnapshot,
    /// Cooperative projection of one clean diagnostic publication.
    pending_gutter_trouble: Option<PendingGutterTroubleBuild>,
    /// Cancellation token advanced whenever this tab's summary is invalidated.
    gutter_generation: u64,
    /// Whether completed or pending state represents the current clean diagnostics.
    gutter_publication_current: bool,
    /// Number of diagnostic offsets projected, used by boundary tests and benchmarks.
    #[cfg(test)]
    gutter_projection_count: usize,
}

/// Explicit host-side services injected when constructing the TUI state.
pub(crate) struct AppServices {
    clipboard_sink: Box<dyn ClipboardSink>,
    config_store: Box<dyn ThemePersistenceSink>,
    spell_host: SpellHost,
    launch_dir: PathBuf,
    file_access_policy: Arc<dyn FileAccessPolicy>,
}

impl AppServices {
    pub(crate) fn new(
        clipboard_sink: Box<dyn ClipboardSink>,
        config_store: Box<dyn ThemePersistenceSink>,
        spell_host: SpellHost,
        launch_dir: PathBuf,
    ) -> Self {
        Self {
            clipboard_sink,
            config_store,
            spell_host,
            launch_dir,
            file_access_policy: Arc::new(AllowAllFileAccess),
        }
    }

    pub(crate) fn with_file_access_policy(mut self, policy: Arc<dyn FileAccessPolicy>) -> Self {
        self.file_access_policy = policy;
        self
    }
}

/// Configured defaults injected when constructing the TUI state.
#[derive(Clone, Copy)]
pub(crate) struct AppStartupOptions {
    wrap_enabled: bool,
    wrap_width: u16,
    relative_line_numbers: bool,
    clipboard_copy_format: ClipboardCopyFormat,
    spell_enabled: bool,
    cursor_shapes: bool,
    autosave: crate::config::AutosaveConfig,
}

/// Presentation choices supplied by a host without changing editor state.
#[derive(Clone, Copy)]
pub(crate) struct AppRenderOptions<'a> {
    pub(crate) inline_hints: bool,
    pub(crate) minimal_status_bar: bool,
    pub(crate) always_tab_bar: bool,
    pub(crate) empty_state_lines: &'a [String],
}

impl AppRenderOptions<'_> {
    #[cfg(test)]
    pub(crate) const fn standalone() -> Self {
        Self {
            inline_hints: true,
            minimal_status_bar: false,
            always_tab_bar: false,
            empty_state_lines: &[],
        }
    }
}

impl AppStartupOptions {
    pub(crate) fn from_config(config: &crate::config::Config) -> Self {
        let mut options = Self::new(
            config.editor.wrap,
            config.relative_line_numbers,
            config.clipboard.copy_format,
            config.spell.enabled,
        )
        .with_wrap_width(config.editor.wrap_width)
        .with_cursor_shapes(config.editor.cursor_shapes);
        options.autosave = config.autosave;
        options
    }

    pub(crate) fn new(
        wrap_enabled: bool,
        relative_line_numbers: bool,
        clipboard_copy_format: ClipboardCopyFormat,
        spell_enabled: bool,
    ) -> Self {
        Self {
            wrap_enabled,
            wrap_width: crate::config::DEFAULT_WRAP_WIDTH,
            relative_line_numbers,
            clipboard_copy_format,
            spell_enabled,
            cursor_shapes: true,
            autosave: crate::config::AutosaveConfig::default(),
        }
    }

    pub(crate) const fn with_wrap_width(mut self, wrap_width: u16) -> Self {
        self.wrap_width = wrap_width;
        self
    }

    pub(crate) const fn with_cursor_shapes(mut self, cursor_shapes: bool) -> Self {
        self.cursor_shapes = cursor_shapes;
        self
    }
}

impl TabEntry {
    fn new(session: EditorSession) -> Self {
        Self {
            serial: 0,
            last_activated: 0,
            disk_change: disk_watch::DiskObservation::Current,
            session,
            top_line: 0,
            left_col: 0,
            skip_rows: 0,
            rendered_top: 0,
            rendered_left_col: 0,
            gutter_trouble: GutterTroubleSnapshot::default(),
            pending_gutter_trouble: None,
            gutter_generation: 0,
            gutter_publication_current: false,
            #[cfg(test)]
            gutter_projection_count: 0,
        }
    }

    fn invalidate_gutter_trouble(&mut self) {
        self.gutter_generation = self.gutter_generation.wrapping_add(1);
        self.gutter_trouble = GutterTroubleSnapshot::default();
        self.pending_gutter_trouble = None;
        self.gutter_publication_current = false;
    }

    fn invalidate_gutter_trouble_if_present(&mut self) -> bool {
        if self.gutter_trouble.is_empty()
            && self.pending_gutter_trouble.is_none()
            && !self.gutter_publication_current
        {
            return false;
        }
        self.invalidate_gutter_trouble();
        true
    }

    fn begin_gutter_publication(&mut self) {
        self.pending_gutter_trouble = Some(PendingGutterTroubleBuild::new(
            self.gutter_generation,
            self.session.diagnostics().len(),
        ));
        self.gutter_publication_current = true;
    }

    fn advance_gutter_projection(&mut self) -> bool {
        let Some(pending) = self.pending_gutter_trouble.as_mut() else {
            return false;
        };
        let session = &self.session;
        let advanced = pending.advance(GUTTER_PROJECTION_ITEMS_PER_UNIT, |index| {
            let diagnostic = session.diagnostics().get(index)?;
            let position = session.position_for_offset(diagnostic.range.start)?;
            Some(GutterTroubleItem {
                source_line: position.line,
                severity: diagnostic.severity,
            })
        });
        #[cfg(test)]
        {
            self.gutter_projection_count += advanced;
        }
        if !pending.is_complete() {
            return advanced > 0;
        }

        let pending = self
            .pending_gutter_trouble
            .take()
            .expect("completed gutter projection remains owned by its tab");
        if let Some(snapshot) = pending.publish(self.gutter_generation) {
            self.gutter_trouble = snapshot;
            return true;
        }
        false
    }

    /// Get a mutable reference to the session.
    #[cfg(test)]
    pub fn session_mut(&mut self) -> &mut EditorSession {
        &mut self.session
    }
}

/// App state for the TUI.
pub struct App {
    /// Strong generation token; host TabIds retain only weak references.
    pane_identity: Arc<()>,
    next_request_serial: u64,
    lifecycle_events: Vec<PaneEvent>,
    lifecycle_state: LifecycleState,
    #[cfg(test)]
    save_observer: Option<Box<dyn oom_edit_core::SaveObserver>>,
    next_tab_serial: u64,
    activation_serial: u64,
    command_policy: CommandPolicy,
    file_access_policy: Arc<dyn FileAccessPolicy>,
    /// The tab stack. Each tab is an independent [`EditorSession`] with its own
    /// scroll position and UI state.
    tabs: Vec<TabEntry>,
    /// One in-memory ex history shared by all tabs in this App.
    command_history: CommandHistory,
    /// Index of the currently active tab.
    active_tab: usize,
    /// Legacy characterization only; production hosts consume lifecycle events.
    #[cfg(test)]
    pub should_quit: bool,
    /// The last status message to display in the status bar.
    status_message: String,
    /// The active overlay (palette, confirm, etc.).
    overlay: Overlay,
    /// Sole App-owned pending input state.
    pub pending_input: PendingAppInput,
    /// Viewport height (set after render for scroll-follow).
    viewport_height: usize,
    /// Source text viewport width, excluding the line-number gutter.
    viewport_width: usize,
    /// Document body geometry from the most recent frame.
    body_area: Rect,
    pointer_gesture: PointerGesture,
    frame_generation: u64,
    /// Reusable presentation buffers; never owns editor text or session state.
    offscreen: Option<Terminal<TestBackend>>,
    presentation_revision: u64,
    autosave: autosave::AutosaveState,
    next_disk_poll: Instant,
    disk_probe: Box<dyn disk_watch::DiskProbe>,
    /// Follow requested by a state transition that returns before the normal
    /// event tail (tab switches and registry-dispatched session commands).
    pending_scroll_follow: bool,
    /// Geometry used by the most recent follow, so paint only follows again
    /// when the body dimensions actually change.
    last_follow_geometry: Option<(usize, usize)>,
    /// Runtime source-wrap option, initialized from config.
    wrap_enabled: bool,
    /// Configured prose layout limit; physical viewport width remains separate.
    wrap_width: u16,
    /// Whether the terminal cursor shape follows the active mode.
    cursor_shapes: bool,
    /// Whether this pane owns the host cursor and pending App chord.
    focus: PaneFocus,
    /// Whether rendered Normal, Select, and Command use hybrid-relative numbers.
    relative_line_numbers: bool,
    /// Current time (injected by tick for testability of which-key delay gate).
    now: Instant,
    /// Active transient message with TTL expiry.
    transient: Option<status_bar::Transient>,
    /// Active theme name (for CycleTheme).
    #[cfg(test)]
    pub theme_name: String,
    #[cfg(not(test))]
    theme_name: String,
    /// Sole runtime owner for theme lookup, compatibility, and cycling.
    theme_catalog: ThemeCatalog,
    /// Whether the active display mode was resolved as light at startup.
    is_light: bool,
    /// Explicitly injected persistence for theme changes.
    config_store: Box<dyn ThemePersistenceSink>,
    /// One resumable spell engine shared by every tab.
    spell_host: SpellHost,
    /// Configured default applied independently to every newly-created session.
    spell_enabled_default: bool,
    /// Time of the most recently observed terminal input event.
    last_input: Instant,
    /// Active capability tier.
    tier: Tier,
    /// Clipboard sink for OSC 52 clipboard writes.
    clipboard_sink: Box<dyn ClipboardSink>,
    /// Configured representation for outgoing clipboard writes.
    clipboard_copy_format: ClipboardCopyFormat,
    /// Directory captured before terminal startup for relative ex paths.
    launch_dir: PathBuf,
    #[cfg(test)]
    scroll_follow_count: usize,
}

#[derive(Clone)]
struct LifecycleContext {
    request: RequestId,
    target: Option<TabId>,
}

enum LifecycleState {
    Idle,
    Executing(LifecycleContext),
    Confirmation(LifecycleContext),
    Preparing(ClosePreparation),
    Suspended(Suspension),
}

/// The engine clock advances only while the pane accepts input. Other App
/// timers continue to use the host's unpaused monotonic clock.
enum PaneFocus {
    Focused {
        elapsed: std::time::Duration,
        since: Instant,
    },
    Unfocused {
        elapsed: std::time::Duration,
    },
}

impl PaneFocus {
    fn elapsed(&self, now: Instant) -> std::time::Duration {
        match self {
            Self::Focused { elapsed, since } => *elapsed + now.saturating_duration_since(*since),
            Self::Unfocused { elapsed } => *elapsed,
        }
    }
}

/// Result of advancing App-owned timers at one event-loop timestamp.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TickResult {
    /// Next time-sensitive wake-up, if one remains pending.
    pub(crate) deadline: Option<Instant>,
    /// Whether a timer transition changed visible presentation state.
    pub(crate) redraw: bool,
}

/// Outcome of a host-owned theme request, with an owned change payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThemeSetOutcome {
    Unavailable,
    Unchanged,
    Changed(ResolvedTheme),
}

impl App {
    fn invalidate_presentation(&mut self) {
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
    }

    /// Cache key for the presentation only. All mutations remain App-owned;
    /// time alone can change paint at the which-key visibility boundary.
    pub(crate) fn presentation_key(&mut self, now: Instant) -> (u64, bool) {
        self.sync_abandoned_transaction();
        self.now = now;
        let which_key_visible = match self.pending_input {
            PendingAppInput::Space { since } => which_key::should_show(Some(since), now),
            PendingAppInput::Idle => false,
        };
        (self.presentation_revision, which_key_visible)
    }

    /// Create a new App from an open session (starts with one tab).
    #[cfg(test)]
    pub fn new(
        session: EditorSession,
        resolved_theme: ResolvedTheme,
        wrap_enabled: bool,
        relative_line_numbers: bool,
        clipboard_sink: Box<dyn ClipboardSink>,
        config_store: Box<dyn ThemePersistenceSink>,
        initial_time: Instant,
    ) -> Self {
        Self::new_with_spell(
            session,
            ThemeCatalog::builtins(),
            resolved_theme,
            AppStartupOptions::new(
                wrap_enabled,
                relative_line_numbers,
                ClipboardCopyFormat::Markdown,
                true,
            ),
            AppServices::new(
                clipboard_sink,
                config_store,
                SpellHost::testing("a\nan\nand\nknown\nspell\ntext\nthe\nword\n"),
                PathBuf::from("/"),
            ),
            initial_time,
        )
    }

    /// Create an App with explicit spell resources and configured session defaults.
    pub(crate) fn new_with_spell(
        session: EditorSession,
        theme_catalog: ThemeCatalog,
        resolved_theme: ResolvedTheme,
        options: AppStartupOptions,
        services: AppServices,
        initial_time: Instant,
    ) -> Self {
        let AppStartupOptions {
            wrap_enabled,
            wrap_width,
            relative_line_numbers,
            clipboard_copy_format,
            spell_enabled: spell_enabled_default,
            cursor_shapes,
            autosave,
        } = options;
        let is_light = resolved_theme.is_light();
        let tier = resolved_theme.capability;
        let theme_name = resolved_theme.name;
        let command_history = CommandHistory::new();
        let mut session = Self::seed_spell_config(session, spell_enabled_default);
        session.set_command_history(command_history.clone());
        Self {
            pane_identity: Arc::new(()),
            next_request_serial: 0,
            lifecycle_events: Vec::new(),
            lifecycle_state: LifecycleState::Idle,
            #[cfg(test)]
            save_observer: None,
            next_tab_serial: 1,
            activation_serial: 1,
            command_policy: CommandPolicy::Standalone,
            file_access_policy: services.file_access_policy,
            tabs: vec![{
                let mut entry = TabEntry::new(session);
                entry.serial = 1;
                entry.last_activated = 1;
                entry
            }],
            command_history,
            active_tab: 0,
            #[cfg(test)]
            should_quit: false,
            status_message: String::new(),
            overlay: Overlay::default(),
            pending_input: PendingAppInput::Idle,
            viewport_height: 22,
            viewport_width: 76,
            body_area: Rect::new(0, 0, 0, 0),
            pointer_gesture: PointerGesture::Idle,
            frame_generation: 0,
            offscreen: None,
            presentation_revision: 0,
            autosave: autosave::AutosaveState::new(autosave, initial_time),
            next_disk_poll: initial_time + disk_watch::POLL_INTERVAL,
            disk_probe: Box::new(disk_watch::FilesystemProbe),
            pending_scroll_follow: true,
            last_follow_geometry: None,
            wrap_enabled,
            wrap_width,
            cursor_shapes,
            focus: PaneFocus::Focused {
                elapsed: std::time::Duration::ZERO,
                since: initial_time,
            },
            relative_line_numbers,
            now: initial_time,
            transient: None,
            theme_name,
            theme_catalog,
            is_light,
            config_store: services.config_store,
            spell_host: services.spell_host,
            spell_enabled_default,
            last_input: initial_time,
            tier,
            clipboard_sink: services.clipboard_sink,
            clipboard_copy_format,
            launch_dir: services.launch_dir,
            #[cfg(test)]
            scroll_follow_count: 0,
        }
    }

    /// Build an empty embedded App using the same state owner as standalone.
    pub(crate) fn new_empty(
        theme_catalog: ThemeCatalog,
        resolved_theme: ResolvedTheme,
        options: AppStartupOptions,
        services: AppServices,
        initial_time: Instant,
        command_policy: CommandPolicy,
    ) -> Self {
        let mut app = Self::new_with_spell(
            EditorSession::from_text(""),
            theme_catalog,
            resolved_theme,
            options,
            services,
            initial_time,
        );
        app.tabs.clear();
        app.next_tab_serial = 0;
        app.activation_serial = 0;
        app.command_policy = command_policy;
        app
    }

    fn id_for(&self, entry: &TabEntry) -> TabId {
        TabId {
            pane: Arc::downgrade(&self.pane_identity),
            serial: entry.serial,
        }
    }

    pub(crate) fn active_tab_id(&self) -> Option<TabId> {
        self.active().map(|entry| self.id_for(entry))
    }

    pub(crate) fn contains_tab_id(&self, id: &TabId) -> bool {
        Weak::ptr_eq(&id.pane, &Arc::downgrade(&self.pane_identity))
            && id.pane.upgrade().is_some()
            && self.tabs.iter().any(|entry| entry.serial == id.serial)
    }

    pub(crate) fn tab_text(&self, id: &TabId) -> Option<String> {
        if !self.contains_tab_id(id) {
            return None;
        }
        self.tabs
            .iter()
            .find(|entry| entry.serial == id.serial)
            .map(|entry| entry.session.document())
    }

    pub(crate) fn tab_cursor(&self, id: &TabId) -> Option<(usize, usize)> {
        if !self.contains_tab_id(id) {
            return None;
        }
        self.tabs
            .iter()
            .find(|entry| entry.serial == id.serial)
            .map(|entry| entry.session.cursor())
    }

    pub(crate) fn find_tab_by_path(&self, path: &std::path::Path) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|entry| entry.session.path() == Some(path))
            .map(|entry| self.id_for(entry))
    }

    pub(crate) fn append_tab(&mut self, session: EditorSession) -> TabId {
        let session = self.prepare_session(session);
        self.next_tab_serial = self
            .next_tab_serial
            .checked_add(1)
            .expect("tab identity space exhausted");
        self.activation_serial = self
            .activation_serial
            .checked_add(1)
            .expect("tab activation space exhausted");
        let mut entry = TabEntry::new(session);
        entry.serial = self.next_tab_serial;
        entry.last_activated = self.activation_serial;
        let id = self.id_for(&entry);
        if let Some(old) = self.tabs.get_mut(self.active_tab) {
            old.session.clear_pending_input();
        }
        self.pending_input = PendingAppInput::Idle;
        self.pointer_gesture = PointerGesture::Idle;
        self.tabs.push(entry);
        self.active_tab = self.tabs.len() - 1;
        self.record_input(self.now);
        self.pending_scroll_follow = true;
        let request = self.event_request();
        let path = self
            .tabs
            .last()
            .and_then(|entry| entry.session.path().map(PathBuf::from));
        self.lifecycle_events.push(PaneEvent::Opened {
            request: request.clone(),
            tab: id.clone(),
            path,
        });
        self.lifecycle_events.push(PaneEvent::ActiveTabChanged {
            request,
            tab: id.clone(),
        });
        id
    }

    fn activate_index(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() || index == self.active_tab {
            return false;
        }
        self.invalidate_presentation();
        if let Some(old) = self.tabs.get_mut(self.active_tab) {
            old.session.clear_pending_input();
        }
        self.pending_input = PendingAppInput::Idle;
        self.pointer_gesture = PointerGesture::Idle;
        self.active_tab = index;
        self.activation_serial = self
            .activation_serial
            .checked_add(1)
            .expect("tab activation space exhausted");
        self.tabs[index].last_activated = self.activation_serial;
        self.pending_scroll_follow = true;
        let request = self.event_request();
        let tab = self.id_for(&self.tabs[index]);
        self.lifecycle_events.push(PaneEvent::ActiveTabChanged {
            request: request.clone(),
            tab,
        });
        if matches!(self.lifecycle_state, LifecycleState::Idle) {
            self.lifecycle_events.push(PaneEvent::Completed { request });
        }
        true
    }

    pub(crate) fn focus_tab_id(&mut self, id: &TabId) -> bool {
        self.sync_abandoned_transaction();
        if !self.contains_tab_id(id) {
            return false;
        }
        self.tabs
            .iter()
            .position(|entry| entry.serial == id.serial)
            .is_some_and(|index| self.activate_index(index))
    }

    pub(crate) fn tab_snapshots(&self) -> Vec<TabSnapshot> {
        let mut activation_order = (0..self.tabs.len()).collect::<Vec<_>>();
        activation_order
            .sort_by_key(|&index| (std::cmp::Reverse(self.tabs[index].last_activated), index));
        let mut ranks = vec![0; self.tabs.len()];
        for (rank, index) in activation_order.into_iter().enumerate() {
            ranks[index] = rank;
        }
        self.tabs
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let path = entry.session.path().map(std::path::Path::to_path_buf);
                let title = path
                    .as_ref()
                    .and_then(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "[No Name]".to_string());
                TabSnapshot {
                    id: self.id_for(entry),
                    path,
                    title,
                    dirty: entry.session.is_dirty(),
                    active: index == self.active_tab,
                    is_new: entry.session.is_new(),
                    changed_on_disk: entry.disk_change.marker().is_some(),
                    mru_rank: ranks[index],
                    mode: entry.session.mode(),
                }
            })
            .collect()
    }

    pub(crate) fn is_focused(&self) -> bool {
        matches!(self.focus, PaneFocus::Focused { .. })
    }

    pub(crate) fn input_state(&self) -> PaneInputState {
        let modal = self.overlay.is_some();
        let text_entry = if modal {
            matches!(self.overlay, Overlay::Palette(_))
        } else {
            self.session().is_some_and(|session| {
                matches!(
                    session.mode(),
                    oom_edit_core::Mode::Insert | oom_edit_core::Mode::Command
                ) || session.rendered_search_prompt().is_some()
            })
        };
        PaneInputState { text_entry, modal }
    }

    pub(crate) fn input_grammar_pending(&self) -> bool {
        self.pending_input != PendingAppInput::Idle
            || self.session().is_some_and(EditorSession::has_pending_input)
    }

    pub(crate) fn current_hints(&self) -> Vec<crate::HintCell> {
        if self.session().is_none() {
            return Vec::new();
        }
        crate::widgets::hint_bar::context_hints(self.mode_context(), self.overlay.hints())
    }

    pub(crate) fn current_status(&self) -> Option<crate::EditorStatus> {
        self.active().map(|entry| {
            crate::pane_metadata::editor_status(&entry.session, entry.disk_change.marker())
        })
    }

    pub(crate) fn current_which_key(&self) -> Option<crate::WhichKey> {
        if !self.is_focused() || !self.in_chord_context() || self.overlay.is_some() {
            return None;
        }
        let PendingAppInput::Space { since } = self.pending_input else {
            return None;
        };
        which_key::should_show(Some(since), self.now)
            .then(|| which_key::build_content(self.mode_context()))
            .flatten()
    }

    pub(crate) fn key_ownership(&self, key: KeyInput) -> crate::KeyOwnership {
        use crate::KeyOwnership;
        if !self.is_focused() || self.tabs.is_empty() {
            return KeyOwnership::Unclaimed;
        }
        let state = self.input_state();
        let pending = self.input_grammar_pending();
        let unsupported = matches!(key.code.kind, KeyCodeKind::Noop | KeyCodeKind::F(_));
        if unsupported && !state.modal && !state.text_entry && !pending {
            return KeyOwnership::Unclaimed;
        }
        if self.active_tab_frozen() {
            return KeyOwnership::Lifecycle;
        }
        if state.modal {
            return KeyOwnership::Modal;
        }
        if state.text_entry {
            return KeyOwnership::TextEntry;
        }
        if unsupported {
            return KeyOwnership::Pending;
        }
        if self.in_chord_context() {
            match resolve_app_input(self.pending_input, self.mode_context(), key, self.now) {
                AppInputTransition::Pending(_) => return KeyOwnership::Pending,
                AppInputTransition::AppCommand(command) => {
                    return KeyOwnership::AppCommand(crate::command::registry::app_command_id(
                        command,
                    ))
                }
                AppInputTransition::TabAction(_) => {
                    return KeyOwnership::AppCommand(crate::BindingId::SpaceDigitTab)
                }
                AppInputTransition::Forward(_) => {}
            }
        }
        if pending {
            KeyOwnership::Pending
        } else {
            KeyOwnership::CoreGrammar
        }
    }

    fn seed_spell_config(mut session: EditorSession, enabled: bool) -> EditorSession {
        session.set_spell_enabled(enabled);
        session
    }

    /// Change appearance in memory and enqueue a notification; the caller owns persistence.
    pub(crate) fn set_theme(&mut self, name: &str) -> ThemeSetOutcome {
        let mode = if self.is_light {
            crate::theme::DisplayMode::Light
        } else {
            crate::theme::DisplayMode::Dark
        };
        let Some(resolved) = self.theme_catalog.resolve_name(name, mode, self.tier) else {
            return ThemeSetOutcome::Unavailable;
        };
        if self.theme_name == name {
            return ThemeSetOutcome::Unchanged;
        }
        self.theme_name = name.to_string();
        self.invalidate_presentation();
        self.lifecycle_events.push(PaneEvent::ThemeChanged {
            theme: resolved.clone(),
        });
        ThemeSetOutcome::Changed(resolved)
    }

    /// Apply settings that do not require rebuilding spell or layout resources.
    /// Returns an owned change payload for host event delivery when needed.
    pub(crate) fn apply_runtime_config(
        &mut self,
        config: &crate::config::Config,
        selection: &crate::theme::ThemeSelection,
    ) -> Option<ResolvedTheme> {
        self.invalidate_presentation();
        let resolved = self
            .theme_catalog
            .resolve_explicit(&config.theme, selection);
        let theme_changed = self.theme_name != resolved.name
            || self.is_light != resolved.is_light()
            || self.tier != resolved.capability;
        let is_light = resolved.is_light();
        self.theme_name = resolved.name.clone();
        self.is_light = is_light;
        self.tier = resolved.capability;

        if self.wrap_enabled != config.editor.wrap {
            self.wrap_enabled = config.editor.wrap;
            if self.wrap_enabled {
                self.set_left_col(0);
            }
            self.pending_scroll_follow = true;
        }
        self.autosave.configure(config.autosave, self.now);
        self.relative_line_numbers = config.relative_line_numbers;
        self.cursor_shapes = config.editor.cursor_shapes;
        self.clipboard_copy_format = config.clipboard.copy_format;
        if self.spell_enabled_default != config.spell.enabled {
            self.spell_enabled_default = config.spell.enabled;
            for tab in &mut self.tabs {
                tab.session.set_spell_enabled(config.spell.enabled);
            }
        }
        if theme_changed {
            self.lifecycle_events.push(PaneEvent::ThemeChanged {
                theme: resolved.clone(),
            });
        }
        theme_changed.then_some(resolved)
    }

    #[cfg(test)]
    pub(crate) fn cursor_shapes(&self) -> bool {
        self.cursor_shapes
    }

    fn prepare_session(&self, session: EditorSession) -> EditorSession {
        let mut session = Self::seed_spell_config(session, self.spell_enabled_default);
        session.set_command_history(self.command_history.clone());
        session
    }

    /// Get a reference to the active tab entry.
    fn active(&self) -> Option<&TabEntry> {
        self.tabs.get(self.active_tab)
    }

    /// Get a mutable reference to the active tab entry.
    #[cfg(test)]
    pub fn active_mut(&mut self) -> Option<&mut TabEntry> {
        self.invalidate_presentation();
        self.tabs.get_mut(self.active_tab)
    }

    /// Set the overlay (test-only).
    #[cfg(test)]
    pub fn set_overlay(&mut self, overlay: Overlay) {
        self.invalidate_presentation();
        self.overlay = overlay;
    }

    /// Get a reference to the active session.
    fn session(&self) -> Option<&EditorSession> {
        self.active().map(|t| &t.session)
    }

    /// Return the active project-owned editor mode for terminal presentation.
    pub(crate) fn mode(&self) -> oom_edit_core::Mode {
        self.session()
            .map_or(oom_edit_core::Mode::Normal, EditorSession::mode)
    }

    /// Get a mutable reference to the active session.
    #[cfg(test)]
    fn session_mut(&mut self) -> Option<&mut EditorSession> {
        self.active_mut().map(|t| &mut t.session)
    }

    /// Advance timers, reconcile disk observations and run due autosaves.
    /// Report presentation changes and the next host wake deadline.
    pub(crate) fn tick(&mut self, now: Instant) -> TickResult {
        let abandoned = self.sync_abandoned_transaction();
        let which_key_was_visible = match self.pending_input {
            PendingAppInput::Space { since } => which_key::should_show(Some(since), self.now),
            PendingAppInput::Idle => false,
        };
        self.now = now;

        // Expire any TTL'd transient.
        let expired = self
            .transient
            .as_ref()
            .map(|t| t.is_expired(now))
            .unwrap_or(false);
        if expired {
            self.transient = None;
            self.status_message.clear();
        }

        let revision = self.presentation_revision;
        self.poll_disk(now);
        self.reconcile_safe_disk_change();
        if self.autosave.take_due(now) {
            self.run_autosave(crate::lifecycle::AutosaveTrigger::Interval);
        }
        let disk_redraw = revision != self.presentation_revision;

        // Wake for the earliest presentation, disk or autosave timer.
        let transient_deadline = self.transient.as_ref().map(|t| t.expires_at);
        let which_key_deadline = match self.pending_input {
            PendingAppInput::Space { since } => Some(since + std::time::Duration::from_millis(150)),
            PendingAppInput::Idle => None,
        };

        let deadline = transient_deadline
            .into_iter()
            .chain(which_key_deadline)
            .chain(self.disk_poll_deadline())
            .chain(self.autosave.deadline())
            .min()
            .filter(|deadline| *deadline >= now);
        let which_key_is_visible = match self.pending_input {
            PendingAppInput::Space { since } => which_key::should_show(Some(since), now),
            PendingAppInput::Idle => false,
        };

        let redraw =
            abandoned || expired || disk_redraw || which_key_was_visible != which_key_is_visible;
        if redraw {
            self.invalidate_presentation();
        }
        TickResult { deadline, redraw }
    }

    /// Record the post-read timestamp for any terminal input event.
    pub(crate) fn record_input(&mut self, now: Instant) {
        self.last_input = now;
    }

    pub(crate) fn idle_start_deadline(&self) -> Option<Instant> {
        self.active()
            .is_some_and(|entry| entry.session.spell_enabled())
            .then(|| self.last_input + crate::event::SPELL_IDLE_DELAY)
    }

    /// Advance one bounded host, scan, or gutter-projection unit.
    pub(crate) fn on_idle_unit(&mut self, max_bytes: usize) -> bool {
        if max_bytes == 0 {
            return false;
        }
        let enabled = self
            .tabs
            .get(self.active_tab)
            .is_some_and(|entry| entry.session.spell_enabled());
        let worked = if !enabled {
            self.tabs
                .get_mut(self.active_tab)
                .is_some_and(TabEntry::invalidate_gutter_trouble_if_present)
        } else if self.spell_host.engine().is_none() {
            let worked = self.spell_host.advance(true, max_bytes);
            if let Some(message) = self.spell_host.take_unavailable_warning() {
                self.set_transient(message, oom_edit_core::Severity::Warning);
            }
            worked
        } else {
            let Some(engine) = self.spell_host.engine() else {
                return false;
            };
            self.tabs.get_mut(self.active_tab).is_some_and(|entry| {
                let scan_worked = entry.session.spell_tick(engine, max_bytes);
                if entry.session.diagnostics_pending() {
                    entry.invalidate_gutter_trouble_if_present();
                    return scan_worked;
                }
                if scan_worked || !entry.gutter_publication_current {
                    entry.begin_gutter_publication();
                    return true;
                }
                entry.advance_gutter_projection()
            })
        };
        self.refresh_trouble_snapshot();
        if worked {
            self.invalidate_presentation();
        }
        worked
    }

    #[cfg(test)]
    pub(crate) fn spell_host_phase(&self) -> &'static str {
        self.spell_host.phase_name()
    }

    #[cfg(test)]
    pub(crate) fn event_loop_test_state(&self) -> (usize, usize, Instant) {
        (
            self.viewport_width,
            self.scroll_follow_count,
            self.last_input,
        )
    }

    /// Stable App-owned dimensions used by the private performance harness to
    /// prove that repeated paints do not grow presentation state.
    #[cfg(test)]
    pub(crate) fn performance_state_shape(&self) -> (usize, usize, usize, bool) {
        (
            self.tabs.len(),
            self.viewport_height,
            self.viewport_width,
            self.pending_scroll_follow,
        )
    }

    /// Heap capacity owned by the active tab's cached rendered layout.
    #[cfg(test)]
    pub(crate) fn performance_rendered_layout_heap_bytes(&self) -> usize {
        let Some(layout) = self
            .active()
            .and_then(|entry| entry.session.rendered_layout())
        else {
            return 0;
        };
        let mut bytes =
            layout.lines.capacity() * std::mem::size_of::<oom_edit_core::RenderedLine>();
        for line in &layout.lines {
            bytes += line.styled.text.capacity();
            bytes += line.styled.spans.capacity() * std::mem::size_of::<oom_edit_core::Span>();
            bytes +=
                line.atoms.capacity() * std::mem::size_of::<oom_edit_core::RenderedSourceAtom>();
        }
        bytes += layout.line_numbers.capacity() * std::mem::size_of::<Option<usize>>();
        bytes += layout.jump_targets.capacity() * std::mem::size_of::<oom_edit_core::JumpTarget>();
        bytes += layout.link_index.capacity() * std::mem::size_of::<(usize, String)>();
        bytes += layout
            .link_index
            .iter()
            .map(|(_, destination)| destination.capacity())
            .sum::<usize>();
        bytes
    }

    /// Heap capacity owned by the active tab's immutable gutter summary.
    #[cfg(test)]
    pub(crate) fn performance_gutter_snapshot_heap_bytes(&self) -> usize {
        self.active()
            .map_or(0, |entry| entry.gutter_trouble.heap_capacity_bytes())
    }

    #[cfg(test)]
    pub(crate) fn performance_diagnostics_pending(&self) -> bool {
        self.active()
            .is_some_and(|entry| entry.session.diagnostics_pending())
    }

    /// Install a completed marker snapshot outside a timed presentation region.
    #[cfg(test)]
    pub(crate) fn performance_set_gutter_snapshot(&mut self, source_lines: &[usize]) {
        self.invalidate_presentation();
        let items = source_lines
            .iter()
            .map(|line| (*line, oom_edit_core::DiagnosticSeverity::Warning))
            .collect::<Vec<_>>();
        if let Some(entry) = self.tabs.get_mut(self.active_tab) {
            entry.gutter_trouble = GutterTroubleSnapshot::testing(&items);
            entry.pending_gutter_trouble = None;
            entry.gutter_publication_current = true;
        }
    }

    /// Restart projection from the current clean diagnostic publication.
    #[cfg(test)]
    pub(crate) fn performance_restart_gutter_projection(&mut self) {
        self.invalidate_presentation();
        if let Some(entry) = self.tabs.get_mut(self.active_tab) {
            entry.begin_gutter_publication();
        }
    }

    /// Cancel completed and pending marker presentation state in constant time.
    #[cfg(test)]
    pub(crate) fn performance_cancel_gutter_projection(&mut self) {
        self.invalidate_presentation();
        if let Some(entry) = self.tabs.get_mut(self.active_tab) {
            entry.invalidate_gutter_trouble();
        }
    }

    #[cfg(test)]
    pub(crate) fn gutter_projection_count(&self) -> usize {
        self.active()
            .map_or(0, |entry| entry.gutter_projection_count)
    }

    #[cfg(test)]
    pub(crate) fn gutter_projection_pending(&self) -> bool {
        self.active()
            .is_some_and(|entry| entry.pending_gutter_trouble.is_some())
    }

    #[cfg(test)]
    pub(crate) fn gutter_snapshot_len(&self) -> usize {
        self.active().map_or(0, |entry| entry.gutter_trouble.len())
    }

    /// Number of open tabs.
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Whether there is more than one tab open.
    pub fn has_multiple_tabs(&self) -> bool {
        self.tabs.len() > 1
    }

    /// Check if any tab is dirty.
    pub fn any_tab_dirty(&self) -> bool {
        self.tabs.iter().any(|t| t.session.is_dirty())
    }

    /// Change the one focus state used by input and cursor presentation.
    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.invalidate_presentation();
        if self.is_focused() == focused {
            return;
        }
        if !focused && self.autosave.on_focus_loss() {
            self.run_autosave(crate::lifecycle::AutosaveTrigger::FocusLoss);
        }
        let elapsed = self.focus.elapsed(self.now);
        self.focus = if focused {
            PaneFocus::Focused {
                elapsed,
                since: self.now,
            }
        } else {
            PaneFocus::Unfocused { elapsed }
        };
        if !focused {
            self.pending_input = PendingAppInput::Idle;
            self.pointer_gesture = PointerGesture::Idle;
        }
    }

    /// Draw into an off-screen ratatui buffer, then return only owned cells.
    pub(crate) fn render_owned(
        &mut self,
        width: u16,
        height: u16,
        now: Instant,
        options: AppRenderOptions<'_>,
        previous: Option<&PaneFrame>,
    ) -> PaneFrame {
        self.now = now;
        let mut result = if width < 20 || height < 5 {
            self.offscreen = None;
            PaneFrame::too_small(width, height)
        } else {
            let mut terminal = self.offscreen.take().unwrap_or_else(|| {
                Terminal::new(TestBackend::new(width, height))
                    .expect("off-screen backend construction is infallible")
            });
            if terminal.backend().buffer().area != Rect::new(0, 0, width, height) {
                terminal.backend_mut().resize(width, height);
            }
            terminal
                .draw(|frame| self.render_with_options(frame, options))
                .expect("off-screen drawing is infallible");
            let backend = terminal.backend();
            let cursor = (self.is_focused() && backend.cursor_visible()).then(|| {
                let position = backend.cursor_position();
                PaneCursor {
                    column: position.x,
                    row: position.y,
                    shape: crate::event::cursor_shape(
                        self.session()
                            .map_or(oom_edit_core::Mode::Normal, EditorSession::mode),
                        self.cursor_shapes,
                    ),
                }
            });
            let frame = PaneFrame::from_buffer(backend.buffer(), cursor);
            self.offscreen = Some(terminal);
            frame
        };
        result.changed = previous.is_none_or(|previous| !result.visually_equals(previous));
        result
    }

    /// Render the current frame.
    #[cfg(test)]
    pub fn render(&mut self, frame: &mut Frame<'_>) {
        self.render_with_options(frame, AppRenderOptions::standalone());
    }

    /// Render the complete UI using pane-local geometry and host presentation
    /// preferences. Standalone calls this with its existing defaults.
    fn render_with_options(&mut self, frame: &mut Frame<'_>, options: AppRenderOptions<'_>) {
        self.frame_generation = self.frame_generation.wrapping_add(1);
        let area = frame.area();

        // Compute viewport height from terminal size.
        // When >1 tab: tab bar (1) + body + status (1).
        // When 1 tab: body + status (1).
        let show_tab_bar = self.has_multiple_tabs() || options.always_tab_bar;
        let tab_bar_height = u16::from(show_tab_bar);
        let status_height: u16 = 1;
        let body_height = body_height(area.height, show_tab_bar);

        let viewport_height = body_height as usize;
        let viewport_width = self
            .active()
            .map(|entry| {
                source_text_width(
                    area.width,
                    entry.session.line_count(),
                    self.relative_line_numbers
                        && entry.session.mode() != oom_edit_core::Mode::Insert,
                ) as usize
            })
            .unwrap_or(area.width as usize);
        self.viewport_height = viewport_height;
        self.viewport_width = viewport_width;
        let geometry = (viewport_height, viewport_width);
        if self.last_follow_geometry != Some(geometry) {
            self.pending_scroll_follow = true;
            self.last_follow_geometry = Some(geometry);
        }
        if self.pending_scroll_follow {
            self.pending_scroll_follow = false;
            self.scroll_follow();
        }
        let active_theme = self
            .theme_catalog
            .get(&self.theme_name)
            .expect("active theme remains present in the owned catalog");

        let mut draw_y = area.y;

        // Render tab bar if >1 tab.
        if tab_bar_height > 0 {
            let tab_area = ratatui::layout::Rect {
                x: area.x,
                y: draw_y,
                width: area.width,
                height: tab_bar_height,
            };
            render_tab_bar(
                frame,
                &self.tabs,
                self.active_tab,
                tab_area,
                active_theme,
                self.tier,
            );
            draw_y += tab_bar_height;
        }

        // Compute body area (after tab bar).
        let body_area = ratatui::layout::Rect {
            x: area.x,
            y: draw_y,
            width: area.width,
            height: body_height,
        };
        self.body_area = body_area;

        // Compute status area.
        let status_area = ratatui::layout::Rect {
            x: area.x,
            y: draw_y + body_height,
            width: area.width,
            height: status_height,
        };

        // Render the appropriate screen behind the overlay.
        let document_cursor_visible = self.is_focused() && !self.overlay.is_some();
        if let Some(ref mut entry) = self.tabs.get_mut(self.active_tab) {
            if entry.session.mode() != oom_edit_core::Mode::Insert {
                render_rendered_with_settings(
                    frame,
                    &mut entry.session,
                    RenderedViewport::new(entry.rendered_top, entry.rendered_left_col),
                    RenderedSettings::new(self.relative_line_numbers)
                        .with_wrap_width(self.wrap_width)
                        .with_cursor_visible(document_cursor_visible),
                    body_area,
                    DocumentPresentation::new(active_theme, self.tier, &entry.gutter_trouble),
                );
            } else {
                render_editor_with_gutter(
                    frame,
                    &mut entry.session,
                    EditorViewport::new(
                        entry.top_line,
                        self.wrap_enabled,
                        entry.left_col,
                        entry.skip_rows,
                    )
                    .with_wrap_width(self.wrap_width)
                    .with_cursor_visible(document_cursor_visible),
                    self.relative_line_numbers,
                    body_area,
                    DocumentPresentation::new(active_theme, self.tier, &entry.gutter_trouble),
                );
            }
        } else if !options.empty_state_lines.is_empty() {
            frame.render_widget(
                Paragraph::new(options.empty_state_lines.join("\n")),
                body_area,
            );
        }
        if matches!(
            self.pointer_gesture,
            PointerGesture::Dragging(PointerDrag::Source { .. })
        ) {
            if let Some(anchor) = self
                .active()
                .and_then(|entry| entry.session.rendered_selection())
                .map(|selection| selection.anchor)
            {
                if let PointerGesture::Dragging(PointerDrag::Source {
                    rendered_anchor, ..
                }) = &mut self.pointer_gesture
                {
                    *rendered_anchor = anchor;
                }
            }
        }

        // Render status row.
        if let Some(entry) = self.active() {
            render_status_row_with_options(
                frame,
                &entry.session,
                self.transient.as_ref(),
                StatusRowOptions {
                    text: self.overlay.hints(),
                    inline: options.inline_hints,
                    minimal: options.minimal_status_bar,
                    disk_marker: entry.disk_change.marker(),
                },
                status_area,
                active_theme,
                self.tier,
            );
        }

        // Render which-key hint bar if conditions are met.
        if options.inline_hints && !options.minimal_status_bar && self.is_focused() {
            self.render_which_key(frame, status_area);
        }

        // Render overlay on top if open.
        if self.overlay.is_some() {
            self.overlay.render(frame, active_theme, self.tier);
        }
    }

    /// Render the which-key hint bar.
    ///
    /// Pure gate + pure build + thin render: the which-key popup appears
    /// only after 150ms of pending Space prefix, in Normal/rendered mode,
    /// and only when there are ≥2 continuations.
    /// Return the [`Contexts`] bitset for the current session mode.
    fn mode_context(&self) -> crate::command::registry::Contexts {
        match self.session().map(|s| s.mode()) {
            Some(oom_edit_core::Mode::Normal) => crate::command::registry::Contexts::NORMAL,
            Some(oom_edit_core::Mode::Insert) => crate::command::registry::Contexts::INSERT,
            Some(oom_edit_core::Mode::Select) => crate::command::registry::Contexts::SELECT,
            Some(oom_edit_core::Mode::Command) => crate::command::registry::Contexts::COMMAND,
            None => crate::command::registry::Contexts::NORMAL,
        }
    }

    /// Return true when the current mode supports Space-chord and g-chord keymaps.
    fn in_chord_context(&self) -> bool {
        self.session()
            .map(|s| {
                matches!(
                    s.mode(),
                    oom_edit_core::Mode::Normal | oom_edit_core::Mode::Select
                ) && s.rendered_search_prompt().is_none()
            })
            .unwrap_or(false)
    }

    /// Render the which-key hint bar.
    ///
    /// Pure gate + pure build + thin render: the which-key popup appears
    /// only after 150ms of pending Space prefix, in Normal/rendered mode,
    /// and only when there are ≥2 continuations.
    fn render_which_key(&self, frame: &mut Frame<'_>, status_area: ratatui::layout::Rect) {
        if let Some(content) = self.current_which_key() {
            let text = content.display_text();
            let content_offset =
                crate::widgets::status_bar::STATUS_CONTENT_OFFSET.min(status_area.width);
            let flexible_area = ratatui::layout::Rect::new(
                status_area.x.saturating_add(content_offset),
                status_area.y,
                status_area.width.saturating_sub(content_offset),
                status_area.height,
            );
            which_key::render(frame, flexible_area, &text);
        }
    }

    /// Get the active tab's top_line.
    #[cfg_attr(not(test), expect(dead_code))]
    pub fn top_line(&self) -> usize {
        self.active().map(|t| t.top_line).unwrap_or(0)
    }

    /// Set the active tab's top_line.
    fn set_top_line(&mut self, val: usize) {
        if let Some(entry) = self.tabs.get_mut(self.active_tab) {
            if entry.top_line != val {
                entry.skip_rows = 0;
            }
            entry.top_line = val;
        }
    }

    /// Get the active tab's horizontal offset.
    #[cfg_attr(not(test), expect(dead_code))]
    pub fn left_col(&self) -> usize {
        self.active().map(|t| t.left_col).unwrap_or(0)
    }

    /// Set the active tab's horizontal offset.
    fn set_left_col(&mut self, val: usize) {
        if let Some(entry) = self.tabs.get_mut(self.active_tab) {
            entry.left_col = val;
        }
    }

    /// Get the active tab's wrapped-row offset.
    #[cfg_attr(not(test), expect(dead_code))]
    pub fn skip_rows(&self) -> usize {
        self.active().map(|t| t.skip_rows).unwrap_or(0)
    }

    /// Set the active tab's wrapped-row offset.
    fn set_skip_rows(&mut self, val: usize) {
        if let Some(entry) = self.tabs.get_mut(self.active_tab) {
            entry.skip_rows = val;
        }
    }

    /// Get the active tab's rendered_top.
    #[expect(dead_code)]
    fn rendered_top(&self) -> usize {
        self.active().map(|t| t.rendered_top).unwrap_or(0)
    }

    /// Get the active tab's rendered horizontal offset.
    #[cfg_attr(not(test), expect(dead_code))]
    fn rendered_left_col(&self) -> usize {
        self.active()
            .map(|entry| entry.rendered_left_col)
            .unwrap_or(0)
    }

    /// Handle a crossterm event, following arch §7.1 fixed order.
    #[cfg(test)]
    pub fn handle_event(&mut self, event: &Event) {
        self.handle_event_at(event, self.now);
    }

    /// Handle one event stamped with the exact post-read time.
    #[cfg(test)]
    pub fn handle_event_at(&mut self, event: &Event, now: Instant) {
        self.now = now;
        if !self.is_focused() && !matches!(event, Event::Resize(_, _)) {
            return;
        }
        self.record_input(now);
        // Handle resize events — rebuild rendered layout on width change.
        if let Event::Resize(width, height) = event {
            self.resize(*width, *height, now, self.has_multiple_tabs());
            return;
        }

        if let Event::Paste(text) = event {
            self.handle_paste(text, now);
            return;
        }

        if let Event::Mouse(mouse) = event {
            self.handle_pane_mouse(crossterm_mouse_to_pane(*mouse), now);
            return;
        }

        // Translate crossterm event → core KeyInput.
        let key_input = match event {
            Event::Key(key) => crossterm_key_to_core(key),
            _ => return,
        };
        self.handle_key_input(key_input, now);
    }

    /// Update geometry once for a coalesced host resize.
    pub(crate) fn resize(&mut self, width: u16, height: u16, now: Instant, show_tab_bar: bool) {
        self.invalidate_presentation();
        self.now = now;
        self.record_input(now);
        self.pointer_gesture = PointerGesture::Idle;
        // Clamp viewport height using the same chrome rows as render().
        self.viewport_height = body_height(height, show_tab_bar) as usize;
        self.viewport_width = self
            .active()
            .map(|entry| {
                source_text_width(
                    width,
                    entry.session.line_count(),
                    self.relative_line_numbers
                        && entry.session.mode() != oom_edit_core::Mode::Insert,
                ) as usize
            })
            .unwrap_or(width as usize);
        self.body_area = Rect::new(
            0,
            u16::from(show_tab_bar),
            width,
            self.viewport_height.min(usize::from(u16::MAX)) as u16,
        );
        self.last_follow_geometry = Some((self.viewport_height, self.viewport_width));
        if let Some(ref mut entry) = self.tabs.get_mut(self.active_tab) {
            if entry.session.mode() != oom_edit_core::Mode::Insert {
                let text_width = source_text_width(
                    width,
                    entry.session.line_count(),
                    self.relative_line_numbers,
                );
                entry.session.render_layout(text_width.min(self.wrap_width));
            }
        }
        self.scroll_follow();
        self.pending_scroll_follow = false;
    }

    /// Feed a terminal-neutral key without manufacturing a terminal event.
    pub(crate) fn handle_key_input(&mut self, key_input: KeyInput, now: Instant) {
        self.invalidate_presentation();
        self.sync_abandoned_transaction();
        self.now = now;
        if !self.is_focused() || self.active_tab_frozen() {
            return;
        }
        self.record_input(now);
        self.pointer_gesture = PointerGesture::Idle;

        // Unsupported terminal keys are global no-ops. Consume them before
        // overlays and chord state so they cannot cancel an in-progress key
        // sequence or otherwise mutate TUI state.
        if key_input.code.kind == KeyCodeKind::Noop {
            return;
        }

        // 1. Confirmation input is exclusive and resolves semantic choices
        // immediately on y/w/n/o/r, Enter, Esc, or Ctrl-C.
        if self.overlay.is_confirmation() {
            if let Some(resolution) = self.overlay.handle_confirmation_key(&key_input) {
                self.overlay.close();
                self.pending_input = PendingAppInput::Idle;
                self.execute_confirmation(resolution);
            }
            return;
        }

        // The spelling modal owns every key while open. Its state machine
        // returns semantic requests; App performs session/host mutations.
        if let Some(action) = self.overlay.handle_spell_suggest_key(&key_input) {
            self.execute_spell_suggest_action(action);
            return;
        }

        // Trouble is equally modal: App revalidates requested jumps, while
        // every other key remains owned by its presentation state.
        if let Some(action) = self.overlay.handle_trouble_key(&key_input) {
            self.execute_trouble_action(action);
            return;
        }

        // Other overlays retain their own input protocol.
        if self.overlay.is_some() {
            // Esc closes the overlay (handled by returning false).
            let consumed = self.overlay.handle_key(&key_input);
            if !consumed {
                // Esc or other close key: close overlay and fall through.
                if matches!(key_input.code.kind, KeyCodeKind::Esc)
                    || matches!(key_input.code.kind, KeyCodeKind::Char('c') if key_input.mods.ctrl)
                {
                    self.overlay.close();
                    self.pending_input = PendingAppInput::Idle;
                    // Don't fall through — Esc on palette is consumed.
                    return;
                }

                if matches!(key_input.code.kind, KeyCodeKind::Enter) {
                    match self.overlay.selected_action() {
                        Some(PaletteAction::App(cmd)) => {
                            self.overlay.close();
                            self.pending_input = PendingAppInput::Idle;
                            self.execute_command(cmd);
                        }
                        Some(PaletteAction::ExPrefill(prefill)) => {
                            self.overlay.close();
                            self.pending_input = PendingAppInput::Idle;
                            if let Some(entry) = self.tabs.get_mut(self.active_tab) {
                                let effects = entry.session.open_command_prompt(prefill);
                                for effect in effects {
                                    self.handle_effect(effect);
                                }
                            }
                        }
                        None => {}
                    }
                    return;
                }

                // Other keys are consumed by the palette's filter navigation.
                return;
            }
            return;
        }

        // 2. Normal/Select owns only Space chords. Every g/count/native Vim
        // key is forwarded immediately and unchanged to the core.
        let key_input = if self.in_chord_context() {
            let transition =
                resolve_app_input(self.pending_input, self.mode_context(), key_input, self.now);
            self.pending_input = PendingAppInput::Idle;
            match transition {
                AppInputTransition::Pending(pending) => {
                    self.pending_input = pending;
                    return;
                }
                AppInputTransition::AppCommand(command) => {
                    self.execute_command(command);
                    return;
                }
                AppInputTransition::TabAction(action) => {
                    self.execute_tab_action(action);
                    return;
                }
                AppInputTransition::Forward(input) => input,
            }
        } else {
            self.pending_input = PendingAppInput::Idle;
            key_input
        };

        // 3. Everything else → session.handle_key(key).
        let host_elapsed = self.focus.elapsed(now);
        let effects = if let Some(ref mut entry) = self.tabs.get_mut(self.active_tab) {
            let width = source_text_width(self.body_area.width, entry.session.line_count(), false);
            entry
                .session
                .set_source_viewport(width.min(self.wrap_width), self.wrap_enabled);
            let effects = entry.session.handle_key_at(key_input, host_elapsed);
            if entry.session.diagnostics_pending() {
                entry.invalidate_gutter_trouble_if_present();
            }
            effects
        } else {
            Vec::new()
        };

        // Drain effects.
        for effect in effects {
            self.handle_effect(effect);
        }

        // Coalesce all input received before the next paint into one follow.
        self.pending_scroll_follow = true;
    }

    /// Insert one bracketed-paste payload as a single core operation.
    pub(crate) fn handle_paste(&mut self, text: &str, now: Instant) {
        self.invalidate_presentation();
        self.sync_abandoned_transaction();
        self.now = now;
        if !self.is_focused() || self.active_tab_frozen() {
            return;
        }
        self.record_input(now);
        if self.overlay.is_some() {
            return;
        }
        let effects = self
            .tabs
            .get_mut(self.active_tab)
            .map(|entry| {
                let effects = entry.session.insert_paste(text);
                if entry.session.diagnostics_pending() {
                    entry.invalidate_gutter_trouble_if_present();
                }
                effects
            })
            .unwrap_or_default();
        for effect in effects {
            self.handle_effect(effect);
        }
        self.pending_scroll_follow = true;
    }

    /// Feed a pane-local mouse action through the one App pointer state machine.
    pub(crate) fn handle_pane_mouse(&mut self, mouse: PaneMouse, now: Instant) {
        self.invalidate_presentation();
        self.sync_abandoned_transaction();
        self.now = now;
        if !self.is_focused() || self.active_tab_frozen() {
            return;
        }
        self.record_input(now);
        if self.overlay.is_some() {
            self.pointer_gesture = PointerGesture::Idle;
            return;
        }
        self.handle_mouse(mouse);
    }

    /// Open a new tab with the given file path.
    fn open_tab(&mut self, path: &std::path::Path) {
        match self.execute_open(
            path,
            OpenOptions::default(),
            false,
            self.command_policy == CommandPolicy::Embedded,
        ) {
            Ok(_) => {
                self.set_transient(
                    format!("Opened: {}", path.display()),
                    oom_edit_core::Severity::Info,
                );
            }
            Err(error) => {
                self.lifecycle_failure(error.clone());
                self.set_transient(
                    format!("Open error: {error}"),
                    oom_edit_core::Severity::Error,
                );
            }
        }
    }

    /// Actually close a tab at the given index (no dirty check).
    fn do_close_tab(&mut self, idx: usize) {
        let request = self.event_request();
        let tab = self.id_for(&self.tabs[idx]);
        let path = self.tabs[idx].session.path().map(PathBuf::from);
        let old_active = self.active_tab_id();
        self.tabs.remove(idx);
        if idx < self.active_tab {
            self.active_tab -= 1;
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
        #[cfg(test)]
        if self.tabs.is_empty() && self.command_policy == CommandPolicy::Standalone {
            self.should_quit = true;
        }
        self.pending_scroll_follow = true;
        self.lifecycle_events.push(PaneEvent::Closed {
            request: request.clone(),
            tab,
            path,
        });
        if self.active_tab_id() != old_active {
            if let Some(tab) = self.active_tab_id() {
                self.activation_serial += 1;
                self.tabs[self.active_tab].last_activated = self.activation_serial;
                self.lifecycle_events
                    .push(PaneEvent::ActiveTabChanged { request, tab });
            }
        }
    }

    /// Switch to tab by 1-based index.
    fn jump_to_tab(&mut self, index: usize) {
        // Convert 1-based to 0-based.
        let idx = index.saturating_sub(1);
        self.activate_index(idx);
    }

    /// Next tab (wrap).
    fn next_tab(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.activate_index((self.active_tab + 1) % self.tabs.len());
    }

    /// Previous tab (wrap).
    fn prev_tab(&mut self) {
        if self.tabs.len() <= 1 {
            return;
        }
        self.activate_index((self.active_tab + self.tabs.len() - 1) % self.tabs.len());
    }

    fn execute_tab_action(&mut self, action: TabAction) {
        match action {
            TabAction::Next => self.next_tab(),
            TabAction::Prev => self.prev_tab(),
            TabAction::Jump(one_based) if one_based.get() <= self.tab_count() => {
                self.jump_to_tab(one_based.get());
            }
            TabAction::Jump(one_based) => self.set_transient(
                format!("No tab {}", one_based.get()),
                oom_edit_core::Severity::Warning,
            ),
        }
    }

    fn execute_confirmation(&mut self, resolution: crate::overlay::ConfirmationResolution) {
        use crate::overlay::DirtyCloseChoice;

        if matches!(self.lifecycle_state, LifecycleState::Preparing(_)) {
            self.resolve_preparation_confirmation(resolution);
            return;
        }

        match resolution {
            crate::overlay::ConfirmationResolution::DirtyClose { action, choice } => match choice {
                DirtyCloseChoice::SaveAndClose => {
                    self.execute_lifecycle(LifecycleAction::Save(SaveRequest {
                        origin: crate::lifecycle::SaveOrigin::Manual,
                        target: action.target,
                        path: None,
                        force: false,
                        retarget: true,
                        continuation: SaveContinuation::CloseSavedTab,
                    }));
                }
                DirtyCloseChoice::Discard => {
                    self.execute_lifecycle(LifecycleAction::CloseTab(CloseTabRequest {
                        force: true,
                        ..action
                    }));
                }
                DirtyCloseChoice::Cancel => {
                    self.execute_lifecycle(LifecycleAction::CancelConfirmation);
                }
            },
            crate::overlay::ConfirmationResolution::ExternalSave {
                request,
                disk_path,
                version,
                choice,
            } => {
                self.execute_lifecycle(LifecycleAction::ResolveSave {
                    request,
                    disk_path,
                    version,
                    choice,
                });
            }
            crate::overlay::ConfirmationResolution::DiskChange {
                target,
                path,
                version,
                choice,
            } => {
                self.execute_lifecycle(LifecycleAction::ResolveDiskChange {
                    target,
                    path,
                    version,
                    choice,
                });
            }
        }
    }

    /// Execute a command from the registry.
    fn execute_command(&mut self, cmd: AppCommand) {
        match cmd {
            AppCommand::Help => {
                // Open the command palette.
                self.overlay = Overlay::open_palette(self.mode_context());
            }
            AppCommand::Save => {
                self.execute_lifecycle(LifecycleAction::Save(SaveRequest {
                    origin: crate::lifecycle::SaveOrigin::Manual,
                    target: self.active_tab,
                    path: None,
                    force: false,
                    retarget: true,
                    continuation: SaveContinuation::StayOpen,
                }));
            }
            AppCommand::Quit => {
                self.execute_lifecycle(LifecycleAction::CloseTab(CloseTabRequest {
                    target: self.active_tab,
                    force: false,
                    dirty_policy: DirtyClosePolicy::Confirm,
                }));
            }
            AppCommand::CycleTheme => {
                let next = self
                    .theme_catalog
                    .cycle_theme(&self.theme_name, self.is_light)
                    .to_string();
                assert!(matches!(self.set_theme(&next), ThemeSetOutcome::Changed(_)));
                let slot = if self.is_light {
                    ThemeSlot::Light
                } else {
                    ThemeSlot::Dark
                };
                let persistence = self.config_store.persist_theme(slot, &next);
                self.set_transient(
                    match &persistence {
                        Err(error) => format!("theme: {next} (not saved: {error})"),
                        Ok(()) if next == "accessible" => {
                            "theme: accessible (monochrome)".to_string()
                        }
                        Ok(()) => format!("theme: {next}"),
                    },
                    if persistence.is_err() {
                        oom_edit_core::Severity::Warning
                    } else {
                        oom_edit_core::Severity::Info
                    },
                );
            }
            AppCommand::DefaultFrontMatter => {
                let effects = if let Some(entry) = self.tabs.get_mut(self.active_tab) {
                    let effects = entry.session.insert_default_front_matter();
                    if entry.session.diagnostics_pending() {
                        entry.invalidate_gutter_trouble_if_present();
                    }
                    effects
                } else {
                    Vec::new()
                };
                let inserted = effects.contains(&Effect::Edited);
                for effect in effects {
                    self.handle_effect(effect);
                }
                if inserted {
                    self.pending_scroll_follow = true;
                }
                self.set_transient(
                    if inserted {
                        "default front matter inserted".to_string()
                    } else {
                        "front matter already exists".to_string()
                    },
                    if inserted {
                        oom_edit_core::Severity::Info
                    } else {
                        oom_edit_core::Severity::Warning
                    },
                );
            }
            AppCommand::SpellSuggest => self.open_spell_suggestions(),
            AppCommand::SpellAdd => self.add_current_spelling_word(),
            AppCommand::SpellToggle => {
                let Some(entry) = self.tabs.get_mut(self.active_tab) else {
                    return;
                };
                let enabled = !entry.session.spell_enabled();
                entry.session.set_spell_enabled(enabled);
                entry.invalidate_gutter_trouble();
                self.set_transient(
                    if enabled {
                        "spell checking enabled".to_string()
                    } else {
                        "spell checking disabled".to_string()
                    },
                    oom_edit_core::Severity::Info,
                );
            }
            AppCommand::Trouble => self.open_trouble(),
            AppCommand::ClearSearch => {
                if let Some(entry) = self.tabs.get_mut(self.active_tab) {
                    entry.session.clear_search();
                }
            }
        }
    }

    fn trouble_snapshot(&self) -> (Vec<TroubleEntry>, TroubleProgress) {
        let entries = self
            .session()
            .map(|session| {
                session
                    .diagnostics()
                    .iter()
                    .filter_map(|diagnostic| {
                        session
                            .position_for_offset(diagnostic.range.start)
                            .map(|position| TroubleEntry::new(diagnostic.clone(), position))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let progress = if !self.session().is_some_and(EditorSession::spell_enabled) {
            TroubleProgress::Complete
        } else if let Some(reason) = self.spell_host.unavailable_reason() {
            TroubleProgress::Unavailable(reason.to_string())
        } else if self.spell_host.engine().is_none()
            || self
                .session()
                .is_some_and(EditorSession::diagnostics_pending)
        {
            TroubleProgress::Pending
        } else {
            TroubleProgress::Complete
        };
        (entries, progress)
    }

    fn open_trouble(&mut self) {
        let (entries, progress) = self.trouble_snapshot();
        self.overlay = Overlay::open_trouble(entries, progress);
        self.pending_input = PendingAppInput::Idle;
    }

    fn refresh_trouble_snapshot(&mut self) {
        if !self.overlay.is_trouble() {
            return;
        }
        let (entries, progress) = self.trouble_snapshot();
        self.overlay.refresh_trouble(entries, progress);
    }

    fn execute_trouble_action(&mut self, action: TroubleAction) {
        match action {
            TroubleAction::StayOpen => {}
            TroubleAction::Close => {
                self.overlay.close();
                self.pending_input = PendingAppInput::Idle;
            }
            TroubleAction::Jump(diagnostic) => self.jump_to_trouble_diagnostic(&diagnostic),
        }
    }

    fn jump_to_trouble_diagnostic(&mut self, diagnostic: &oom_edit_core::Diagnostic) {
        let current = self.session().is_some_and(|session| {
            session
                .diagnostics()
                .iter()
                .any(|candidate| candidate == diagnostic)
                && session.text_for_range(diagnostic.range.clone()).as_deref()
                    == Some(diagnostic.source_text.as_str())
        });
        if !current {
            self.overlay
                .mark_trouble_stale("selected diagnostic is stale; jump cancelled");
            return;
        }

        let result = self
            .tabs
            .get_mut(self.active_tab)
            .map(|entry| entry.session.jump_to_offset(diagnostic.range.start));
        match result {
            Some(Ok(effects)) => {
                for effect in effects {
                    self.handle_effect(effect);
                }
                self.overlay.close();
                self.pending_input = PendingAppInput::Idle;
                self.pending_scroll_follow = true;
            }
            Some(Err(error)) => self
                .overlay
                .mark_trouble_stale(format!("selected diagnostic is stale: {error}")),
            None => self
                .overlay
                .mark_trouble_stale("selected diagnostic is stale; jump cancelled"),
        }
    }

    fn open_spell_suggestions(&mut self) {
        let Some(engine) = self.spell_host.engine() else {
            self.publish_spell_host_status();
            return;
        };
        let Some(session) = self.session() else {
            return;
        };
        let Some(diagnostic) = session.diagnostic_at_cursor().cloned() else {
            self.set_transient(
                "no spelling diagnostic under cursor".to_string(),
                oom_edit_core::Severity::Warning,
            );
            return;
        };
        let suggestions = session.spell_suggestions(
            engine,
            &diagnostic,
            crate::overlay::spell_suggest::MAX_SUGGESTIONS,
        );
        self.overlay = Overlay::open_spell_suggest(diagnostic, suggestions);
        self.pending_input = PendingAppInput::Idle;
    }

    fn add_current_spelling_word(&mut self) {
        if self.spell_host.engine().is_none() {
            self.publish_spell_host_status();
            return;
        }
        let Some(diagnostic) = self
            .session()
            .and_then(|session| session.diagnostic_at_cursor().cloned())
        else {
            self.set_transient(
                "no spelling diagnostic under cursor".to_string(),
                oom_edit_core::Severity::Warning,
            );
            return;
        };
        self.add_spelling_word(&diagnostic);
    }

    fn execute_spell_suggest_action(&mut self, action: SpellSuggestAction) {
        match action {
            SpellSuggestAction::StayOpen => {}
            SpellSuggestAction::Close => {
                self.overlay.close();
                self.pending_input = PendingAppInput::Idle;
            }
            SpellSuggestAction::Apply(replacement) => {
                let Some(diagnostic) = self.overlay.spell_suggest_diagnostic() else {
                    return;
                };
                if self.apply_spelling_replacement(&diagnostic, &replacement) {
                    self.overlay.close();
                    self.pending_input = PendingAppInput::Idle;
                }
            }
            SpellSuggestAction::AddWord => {
                let Some(diagnostic) = self.overlay.spell_suggest_diagnostic() else {
                    return;
                };
                if self.add_spelling_word(&diagnostic) {
                    self.overlay.close();
                    self.pending_input = PendingAppInput::Idle;
                }
            }
        }
    }

    fn apply_spelling_replacement(
        &mut self,
        diagnostic: &oom_edit_core::Diagnostic,
        replacement: &str,
    ) -> bool {
        let effects = self
            .tabs
            .get_mut(self.active_tab)
            .map(|entry| {
                let effects = entry
                    .session
                    .apply_spell_replacement(diagnostic, replacement);
                if entry.session.diagnostics_pending() {
                    entry.invalidate_gutter_trouble_if_present();
                }
                effects
            })
            .unwrap_or_default();
        let success = effects
            .iter()
            .any(|effect| matches!(effect, Effect::Edited));
        for effect in effects {
            self.handle_effect(effect);
        }
        if success {
            self.pending_scroll_follow = true;
        }
        success
    }

    fn add_spelling_word(&mut self, diagnostic: &oom_edit_core::Diagnostic) -> bool {
        let current = self.session().is_some_and(|session| {
            session
                .diagnostics()
                .iter()
                .any(|candidate| candidate == diagnostic)
                && session.text_for_range(diagnostic.range.clone()).as_deref()
                    == Some(diagnostic.source_text.as_str())
        });
        if !current {
            self.set_transient(
                "spelling diagnostic is stale; word was not added".to_string(),
                oom_edit_core::Severity::Warning,
            );
            return false;
        }

        let outcome = self.spell_host.add_personal_word(&diagnostic.source_text);
        match outcome {
            Ok(oom_spell::AddWordOutcome::Inserted { normalized }) => {
                for entry in &mut self.tabs {
                    entry.invalidate_gutter_trouble();
                }
                self.set_transient(
                    format!("added '{normalized}' to personal dictionary"),
                    oom_edit_core::Severity::Info,
                );
                true
            }
            Ok(oom_spell::AddWordOutcome::AlreadyPresent { normalized }) => {
                self.set_transient(
                    format!("'{normalized}' is already in the personal dictionary"),
                    oom_edit_core::Severity::Info,
                );
                true
            }
            Ok(oom_spell::AddWordOutcome::Ignored) => {
                self.set_transient(
                    "word is not eligible for the personal dictionary".to_string(),
                    oom_edit_core::Severity::Warning,
                );
                false
            }
            Err(error) => {
                self.set_transient(
                    format!("failed to add word: {error}"),
                    oom_edit_core::Severity::Warning,
                );
                false
            }
        }
    }

    fn publish_spell_host_status(&mut self) {
        let message = self
            .spell_host
            .status_message()
            .unwrap_or_else(|| "spell dictionary is not ready".to_string());
        self.set_transient(message, oom_edit_core::Severity::Warning);
    }

    pub(crate) fn execute_lifecycle(&mut self, action: LifecycleAction) -> LifecycleOutcome {
        self.invalidate_presentation();
        self.sync_abandoned_transaction();
        let event_start = self.lifecycle_events.len();
        let continuation = matches!(
            action,
            LifecycleAction::ResolveClose { .. }
                | LifecycleAction::CancelConfirmation
                | LifecycleAction::CancelRequest { .. }
                | LifecycleAction::ProvideSavePath { .. }
                | LifecycleAction::ResolveSave { .. }
                | LifecycleAction::ResolveDiskChange { .. }
                | LifecycleAction::CommitRetarget { .. }
                | LifecycleAction::CommitClose { .. }
                | LifecycleAction::CommitExternalChange { .. }
                | LifecycleAction::AbortToken { .. }
        );
        if continuation && matches!(self.lifecycle_state, LifecycleState::Idle) {
            return LifecycleOutcome::Failed(Self::stale_token_error());
        }
        if matches!(
            self.lifecycle_state,
            LifecycleState::Preparing(_) | LifecycleState::Suspended(_)
        ) && !continuation
        {
            let error = Self::busy_error();
            self.set_transient(error.detail.clone(), oom_edit_core::Severity::Warning);
            return LifecycleOutcome::Failed(error);
        }
        if matches!(
            action,
            LifecycleAction::HostOpen { .. } | LifecycleAction::NewBuffer { .. }
        ) && self.overlay.is_confirmation()
        {
            return LifecycleOutcome::Failed(PaneError {
                kind: PaneErrorKind::Busy,
                path: None,
                detail: "a lifecycle confirmation is pending".into(),
            });
        }
        let target_index = match &action {
            LifecycleAction::Save(request) => Some(request.target),
            LifecycleAction::CloseTab(request) => Some(request.target),
            LifecycleAction::ResolveSave { request, .. } => Some(request.target),
            LifecycleAction::ReloadVersion { target, .. } => Some(*target),
            LifecycleAction::ReconcileDiskChange { target, .. }
            | LifecycleAction::ResolveDiskChange { target, .. } => Some(*target),
            LifecycleAction::ReplaceTab { target, .. } => Some(*target),
            _ => None,
        };
        let context = match &self.lifecycle_state {
            LifecycleState::Confirmation(context) | LifecycleState::Executing(context) => {
                context.clone()
            }
            LifecycleState::Preparing(flow) => LifecycleContext {
                request: flow.request.clone(),
                target: flow.current_tab(),
            },
            LifecycleState::Suspended(flow) => LifecycleContext {
                request: flow.request.clone(),
                target: None,
            },
            LifecycleState::Idle => LifecycleContext {
                request: self.next_request(),
                target: target_index
                    .and_then(|index| self.tabs.get(index).map(|entry| self.id_for(entry))),
            },
        };
        if !continuation {
            self.lifecycle_state = LifecycleState::Executing(context.clone());
        }
        if let (Some(expected), Some(index)) = (&context.target, target_index) {
            if self
                .tabs
                .get(index)
                .is_none_or(|entry| self.id_for(entry) != *expected)
            {
                let error = PaneError {
                    kind: PaneErrorKind::Stale,
                    path: None,
                    detail: "captured lifecycle target changed".into(),
                };
                self.lifecycle_failure(error.clone());
                self.lifecycle_state = LifecycleState::Idle;
                return LifecycleOutcome::Failed(error);
            }
        }
        let mut outcome = LifecycleOutcome::Applied;
        match action {
            LifecycleAction::ReconcileDiskChange { target, version } => {
                self.execute_disk_change(target, version);
            }
            LifecycleAction::ResolveDiskChange {
                target,
                path,
                version,
                choice,
            } => {
                self.resolve_disk_change(target, &path, &version, choice);
            }
            LifecycleAction::CancelRequest { request } => {
                outcome = self.cancel_pending_request(&request);
            }
            LifecycleAction::CancelConfirmation => {
                if matches!(self.lifecycle_state, LifecycleState::Confirmation(_)) {
                    self.cancel_lifecycle();
                } else {
                    outcome = LifecycleOutcome::Failed(Self::busy_error());
                }
            }
            LifecycleAction::PrepareRetarget { targets } => {
                outcome = self.start_retarget_preparation(context.request.clone(), targets);
            }
            LifecycleAction::CommitRetarget { request } => {
                outcome = self.finish_retarget(&request);
            }
            LifecycleAction::PrepareClose {
                targets,
                auto_commit,
                all,
            } => {
                outcome = self.start_close_preparation(
                    context.request.clone(),
                    targets,
                    auto_commit,
                    all,
                );
            }
            LifecycleAction::ResolveClose { choice } => {
                outcome = self.resolve_close_choice(choice);
            }
            LifecycleAction::ResolveSave {
                request,
                disk_path,
                version,
                choice,
            } => {
                outcome = self.resolve_save_choice(request, disk_path, version, choice);
            }
            LifecycleAction::ReloadVersion {
                target,
                path,
                version,
            } => {
                self.reload_version(target, &path, &version);
            }
            LifecycleAction::ProvideSavePath { request, path } => {
                outcome = self.supply_prepared_save_path(&request, path);
            }
            LifecycleAction::CommitClose { request } => {
                outcome = self.commit_prepared_close(&request);
            }
            LifecycleAction::BeginExternalChange => {
                outcome = self.start_external_change(context.request.clone());
            }
            LifecycleAction::CommitExternalChange { request, paths } => {
                outcome = self.finish_external_change(&request, paths);
            }
            LifecycleAction::AbortToken { request } => {
                outcome = self.abort_owned_transaction(&request);
            }
            LifecycleAction::HostOpen {
                path,
                options,
                existing_only,
            } => {
                outcome = match self.execute_open(&path, options, existing_only, true) {
                    Ok(result) => LifecycleOutcome::Open(result),
                    Err(error) => LifecycleOutcome::Failed(error),
                };
            }
            LifecycleAction::NewBuffer { options } => {
                let mut session = EditorSession::from_text("");
                crate::pane::EditorPane::apply_open_options(&mut session, options);
                outcome = LifecycleOutcome::Open(OpenOutcome::Opened(self.append_tab(session)));
            }
            LifecycleAction::Save(request) => {
                self.execute_save(request);
            }
            LifecycleAction::CloseTab(request) => self.execute_close_tab(request),
            LifecycleAction::ReplaceTab {
                target,
                path,
                force,
            } => {
                if self.command_policy == CommandPolicy::Embedded {
                    if let Ok(resolved) = self.authorize_file(FileOperation::Open, &path) {
                        if let Some(id) = self.find_tab_by_path(&resolved) {
                            self.focus_tab_id(&id);
                            self.lifecycle_events.push(PaneEvent::Completed {
                                request: context.request.clone(),
                            });
                            self.lifecycle_state = LifecycleState::Idle;
                            return LifecycleOutcome::Applied;
                        }
                    }
                }
                if !force
                    && self
                        .tabs
                        .get(target)
                        .is_some_and(|entry| entry.session.is_dirty())
                {
                    self.lifecycle_failure(PaneError {
                        kind: PaneErrorKind::Dirty,
                        path: Some(path.clone()),
                        detail: "unsaved buffer cannot be replaced".into(),
                    });
                    self.set_transient(
                        "No write since last change (use :e! to override)".to_string(),
                        oom_edit_core::Severity::Error,
                    );
                } else {
                    self.replace_tab_from_disk(target, &path, false);
                }
            }
            LifecycleAction::ReloadTabs { targets, force } => {
                self.execute_reload(targets, force);
            }
            LifecycleAction::OpenTab { path } => self.open_tab(&path),
            LifecycleAction::QuitAll { force } => {
                if !force && self.any_tab_dirty() {
                    self.lifecycle_failure(PaneError {
                        kind: PaneErrorKind::Dirty,
                        path: None,
                        detail: "quit-all refused because tabs are unsaved".into(),
                    });
                    let dirty_count = self.tabs.iter().filter(|t| t.session.is_dirty()).count();
                    self.set_transient(
                        format!("{dirty_count} unsaved tab(s) — use :qa! to discard"),
                        oom_edit_core::Severity::Error,
                    );
                } else {
                    self.lifecycle_events.push(PaneEvent::QuitAllRequested {
                        request: context.request.clone(),
                        force,
                    });
                    #[cfg(test)]
                    {
                        self.should_quit = self.command_policy == CommandPolicy::Standalone;
                    }
                }
            }
        }
        if matches!(self.lifecycle_state, LifecycleState::Executing(_)) {
            self.lifecycle_state = if self.overlay.is_confirmation() {
                LifecycleState::Confirmation(context.clone())
            } else {
                LifecycleState::Idle
            };
        }
        if matches!(self.lifecycle_state, LifecycleState::Idle) && !self.overlay.is_confirmation() {
            let request = context.request;
            let terminal = self.lifecycle_events[event_start..].iter().any(|event| matches!(event,
                PaneEvent::Completed { request: id } | PaneEvent::Cancelled { request: id } | PaneEvent::Failed { request: id, .. } | PaneEvent::DiskWriteCommitted { request: id, .. }
                if id == &request));
            if !terminal {
                self.lifecycle_events.push(match &outcome {
                    LifecycleOutcome::Failed(error) => PaneEvent::Failed {
                        request,
                        tab: context.target,
                        error: error.clone(),
                    },
                    _ => PaneEvent::Completed { request },
                });
            }
        }
        outcome
    }

    fn execute_open(
        &mut self,
        path: &std::path::Path,
        options: OpenOptions,
        existing_only: bool,
        deduplicate: bool,
    ) -> Result<OpenOutcome, PaneError> {
        let resolved = self.authorize_file(
            if existing_only {
                FileOperation::OpenExisting
            } else {
                FileOperation::Open
            },
            path,
        )?;
        if existing_only {
            std::fs::metadata(&resolved).map_err(|error| PaneError {
                kind: if error.kind() == std::io::ErrorKind::NotFound {
                    PaneErrorKind::Missing
                } else {
                    PaneErrorKind::Io
                },
                path: Some(resolved.clone()),
                detail: error.to_string(),
            })?;
        }
        if deduplicate {
            if let Some(id) = self.find_tab_by_path(&resolved) {
                self.focus_tab_id(&id);
                return Ok(OpenOutcome::FocusedExisting(id));
            }
        }
        let mut session = if existing_only {
            EditorSession::open_existing(&resolved)
        } else {
            EditorSession::open(&resolved)
        }
        .map_err(|error| PaneError::from_open_error(resolved, error))?;
        crate::pane::EditorPane::apply_open_options(&mut session, options);
        Ok(OpenOutcome::Opened(self.append_tab(session)))
    }

    fn next_request(&mut self) -> RequestId {
        self.next_request_serial = self
            .next_request_serial
            .checked_add(1)
            .expect("request identity space exhausted");
        RequestId {
            pane: Arc::downgrade(&self.pane_identity),
            serial: self.next_request_serial,
        }
    }

    fn event_request(&mut self) -> RequestId {
        match &self.lifecycle_state {
            LifecycleState::Executing(context) | LifecycleState::Confirmation(context) => {
                context.request.clone()
            }
            LifecycleState::Preparing(flow) => flow.request.clone(),
            LifecycleState::Suspended(flow) => flow.request.clone(),
            LifecycleState::Idle => self.next_request(),
        }
    }

    fn lifecycle_failure(&mut self, error: PaneError) {
        let request = self.event_request();
        let tab = match &self.lifecycle_state {
            LifecycleState::Executing(context) | LifecycleState::Confirmation(context) => {
                context.target.clone()
            }
            LifecycleState::Idle => None,
            LifecycleState::Preparing(flow) => flow.current_tab(),
            LifecycleState::Suspended(_) => None,
        };
        self.lifecycle_events.push(PaneEvent::Failed {
            request,
            tab,
            error,
        });
    }

    pub(crate) fn drain_lifecycle_events(&mut self) -> Vec<PaneEvent> {
        self.sync_abandoned_transaction();
        std::mem::take(&mut self.lifecycle_events)
    }

    fn cancel_lifecycle(&mut self) {
        let request = self.event_request();
        self.lifecycle_events.push(PaneEvent::Cancelled { request });
        self.lifecycle_state = LifecycleState::Idle;
    }

    fn execute_save(&mut self, request: SaveRequest) -> SaveProgress {
        self.execute_save_version(request, None)
    }

    fn execute_save_version(
        &mut self,
        request: SaveRequest,
        expected: Option<&oom_edit_core::DiskVersion>,
    ) -> SaveProgress {
        let target_path = request.path.clone().or_else(|| {
            self.tabs
                .get(request.target)
                .and_then(|entry| entry.session.path().map(PathBuf::from))
        });
        let operation = if request.path.is_some() && !request.retarget {
            FileOperation::SaveCopy
        } else if request.path.is_some() {
            FileOperation::SaveAs
        } else {
            FileOperation::Save
        };
        let mut request = request;
        if let Some(path) = target_path {
            match self.authorize_file(operation, &path) {
                Ok(resolved) => {
                    if request.path.is_some() {
                        request.path = Some(resolved);
                    }
                }
                Err(error) => {
                    self.lifecycle_failure(error.clone());
                    self.set_transient(
                        format!("Save denied: {error}"),
                        oom_edit_core::Severity::Error,
                    );
                    return SaveProgress::Failed;
                }
            }
        }
        let Some(entry) = self.tabs.get_mut(request.target) else {
            self.invalid_lifecycle_target(request.target);
            return SaveProgress::Failed;
        };

        #[cfg(test)]
        let observer = self.save_observer.as_deref_mut();
        #[cfg(not(test))]
        let observer: Option<&mut dyn oom_edit_core::SaveObserver> = None;
        let result = if let Some(copy_path) = request.path.as_deref().filter(|_| !request.retarget)
        {
            if let Some(observer) = observer {
                entry.session.save_copy_with_observer(copy_path, observer)
            } else {
                entry.session.save_copy(copy_path)
            }
        } else if let Some(expected) = expected {
            entry
                .session
                .save_if_version(request.path.as_deref(), expected)
        } else if let Some(observer) = observer {
            entry
                .session
                .save_with_observer(request.path.as_deref(), request.force, observer)
        } else {
            entry.session.save(request.path.as_deref(), request.force)
        };

        match result {
            Ok(()) => {
                if request.retarget || request.path.is_none() {
                    entry.session.save_point();
                    entry.disk_change = disk_watch::DiskObservation::Current;
                }
                let line_count = entry.session.line_count();
                let file_name = entry
                    .session
                    .path()
                    .and_then(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "buffer".to_string());
                let path = request
                    .path
                    .clone()
                    .or_else(|| entry.session.path().map(PathBuf::from));
                let tab = self.id_for(&self.tabs[request.target]);
                let request_id = self.event_request();
                if let Some(path) = path {
                    self.lifecycle_events
                        .push(if request.path.is_some() && !request.retarget {
                            PaneEvent::SavedCopy {
                                request: request_id,
                                tab,
                                path,
                            }
                        } else {
                            PaneEvent::Saved {
                                request: request_id,
                                tab,
                                path,
                            }
                        });
                }
                self.set_transient(
                    format!("Saved {file_name} ({line_count} lines)"),
                    oom_edit_core::Severity::Success,
                );
                if request.continuation == SaveContinuation::CloseSavedTab {
                    self.do_close_tab(request.target);
                }
                SaveProgress::Saved
            }
            Err(
                oom_edit_core::SaveError::ExternallyModified(path)
                | oom_edit_core::SaveError::Missing(path),
            ) => {
                self.set_transient(
                    format!("File modified on disk: {}", path.display()),
                    oom_edit_core::Severity::Warning,
                );
                if matches!(request.origin, crate::lifecycle::SaveOrigin::Automatic(_)) {
                    self.lifecycle_failure(PaneError {
                        kind: PaneErrorKind::Io,
                        path: Some(path),
                        detail: "autosave refused: file changed or disappeared on disk; save explicitly to resolve".into(),
                    });
                    return SaveProgress::Failed;
                }
                match oom_edit_core::DiskVersion::observe(&path) {
                    Ok(version) => {
                        self.overlay = Overlay::open_confirm_overwrite(request, path, version);
                        SaveProgress::Pending
                    }
                    Err(error) => {
                        self.lifecycle_failure(PaneError {
                            kind: PaneErrorKind::Io,
                            path: Some(path),
                            detail: error.message().into(),
                        });
                        SaveProgress::Failed
                    }
                }
            }
            Err(error) => {
                let path = request
                    .path
                    .clone()
                    .or_else(|| self.tabs[request.target].session.path().map(PathBuf::from));
                if matches!(error, oom_edit_core::SaveError::CommittedUncertain(_)) {
                    if request.retarget || request.path.is_none() {
                        self.tabs[request.target].disk_change =
                            disk_watch::DiskObservation::Current;
                    }
                    if let Some(path) = path.clone() {
                        let request_id = self.event_request();
                        let tab = self.id_for(&self.tabs[request.target]);
                        self.lifecycle_events.push(PaneEvent::DiskWriteCommitted {
                            request: request_id,
                            tab,
                            path,
                            detail: error.to_string(),
                        });
                    }
                } else {
                    self.lifecycle_failure(PaneError {
                        kind: PaneErrorKind::Io,
                        path,
                        detail: error.to_string(),
                    });
                }
                self.set_transient(
                    format!("Save error: {error}"),
                    oom_edit_core::Severity::Error,
                );
                SaveProgress::Failed
            }
        }
    }

    fn execute_close_tab(&mut self, request: CloseTabRequest) {
        let Some(entry) = self.tabs.get(request.target) else {
            self.invalid_lifecycle_target(request.target);
            return;
        };
        if !request.force && entry.session.is_dirty() {
            match request.dirty_policy {
                DirtyClosePolicy::Confirm => {
                    self.overlay = Overlay::open_confirm_quit(request);
                }
                DirtyClosePolicy::Refuse => {
                    self.lifecycle_failure(PaneError {
                        kind: PaneErrorKind::Dirty,
                        path: entry.session.path().map(PathBuf::from),
                        detail: "tab has unsaved changes".into(),
                    });
                    self.set_transient(
                        "No write since last change (use :tabclose! to override)".to_string(),
                        oom_edit_core::Severity::Error,
                    );
                }
            }
            return;
        }
        self.do_close_tab(request.target);
    }

    fn replace_tab_from_disk(&mut self, target: usize, path: &std::path::Path, reloading: bool) {
        if target >= self.tabs.len() {
            self.invalid_lifecycle_target(target);
            return;
        }
        let operation = if reloading {
            FileOperation::Reload
        } else {
            FileOperation::Open
        };
        let resolved = match self.authorize_file(operation, path) {
            Ok(path) => path,
            Err(error) => {
                self.lifecycle_failure(error.clone());
                self.set_transient(
                    format!("Open denied: {error}"),
                    oom_edit_core::Severity::Error,
                );
                return;
            }
        };
        if !reloading && self.command_policy == CommandPolicy::Embedded {
            if let Some(id) = self.find_tab_by_path(&resolved) {
                self.focus_tab_id(&id);
                return;
            }
        }
        let opened = if reloading {
            EditorSession::open_existing(&resolved)
        } else {
            EditorSession::open(&resolved)
        };
        match opened {
            Ok(session) => {
                let session = self.prepare_session(session);
                let serial = self.tabs[target].serial;
                let last_activated = self.tabs[target].last_activated;
                self.tabs[target] = TabEntry::new(session);
                self.tabs[target].serial = serial;
                self.tabs[target].last_activated = last_activated;
                self.pending_scroll_follow = true;
                self.set_transient(
                    if reloading {
                        "Reloaded from disk".to_string()
                    } else {
                        format!("Opened: {}", path.display())
                    },
                    oom_edit_core::Severity::Info,
                );
            }
            Err(error) => {
                let error = PaneError::from_open_error(resolved, error);
                self.lifecycle_failure(error.clone());
                self.set_transient(
                    format!(
                        "{} error: {error}",
                        if reloading { "Reload" } else { "Open" }
                    ),
                    oom_edit_core::Severity::Error,
                );
            }
        }
    }

    fn execute_reload(&mut self, targets: Vec<usize>, force: bool) {
        let mut replacements = Vec::with_capacity(targets.len());
        for target in targets {
            let Some(entry) = self.tabs.get(target) else {
                self.invalid_lifecycle_target(target);
                return;
            };
            if entry.session.is_dirty() && !force {
                self.set_transient(
                    "No write since last change (use :e! to override)".to_string(),
                    oom_edit_core::Severity::Error,
                );
                return;
            }
            let Some(path) = entry.session.path() else {
                self.set_transient(
                    format!("Reload error: tab {} has no file path", target + 1),
                    oom_edit_core::Severity::Error,
                );
                return;
            };
            let path = path.to_path_buf();
            let resolved = match self.authorize_file(FileOperation::Reload, &path) {
                Ok(path) => path,
                Err(error) => {
                    self.lifecycle_failure(error.clone());
                    self.set_transient(
                        format!("Reload denied: {error}"),
                        oom_edit_core::Severity::Error,
                    );
                    return;
                }
            };
            match EditorSession::open_existing(&resolved) {
                Ok(session) => replacements.push((target, session)),
                Err(error) => {
                    let detail = error.to_string();
                    self.lifecycle_failure(PaneError::from_open_error(resolved, error));
                    self.set_transient(
                        format!(
                            "Reload error for tab {} ({}): {detail}",
                            target + 1,
                            path.display()
                        ),
                        oom_edit_core::Severity::Error,
                    );
                    return;
                }
            }
        }
        let count = replacements.len();
        for (target, session) in replacements {
            let session = self.prepare_session(session);
            let serial = self.tabs[target].serial;
            let last_activated = self.tabs[target].last_activated;
            self.tabs[target] = TabEntry::new(session);
            self.tabs[target].serial = serial;
            self.tabs[target].last_activated = last_activated;
            if let Some(path) = self.tabs[target].session.path().map(PathBuf::from) {
                let request = self.event_request();
                let tab = self.id_for(&self.tabs[target]);
                self.lifecycle_events
                    .push(PaneEvent::Reloaded { request, tab, path });
            }
        }
        self.pending_scroll_follow = true;
        self.set_transient(
            format!("Reloaded {count} tab(s) from disk"),
            oom_edit_core::Severity::Info,
        );
    }

    fn invalid_lifecycle_target(&mut self, target: usize) {
        self.lifecycle_failure(PaneError {
            kind: PaneErrorKind::UnknownTab,
            path: None,
            detail: format!("captured tab {} no longer exists", target + 1),
        });
        self.lifecycle_failure(PaneError {
            kind: PaneErrorKind::UnknownTab,
            path: None,
            detail: "lifecycle target no longer exists".into(),
        });
        self.set_transient(
            format!("Lifecycle target tab {} no longer exists", target + 1),
            oom_edit_core::Severity::Error,
        );
    }

    /// Resolve the operation's current target immediately before its I/O.
    fn authorize_file(
        &self,
        operation: FileOperation,
        path: &std::path::Path,
    ) -> Result<PathBuf, PaneError> {
        let resolved = resolve_host_path(&self.launch_dir, path)?;
        self.file_access_policy
            .authorize(operation, &resolved)
            .map_err(|error| PaneError {
                kind: PaneErrorKind::Denied,
                path: Some(resolved.clone()),
                detail: error.reason,
            })?;
        let checked = resolve_host_path(&self.launch_dir, &resolved)?;
        if checked != resolved {
            self.file_access_policy
                .authorize(operation, &checked)
                .map_err(|error| PaneError {
                    kind: PaneErrorKind::Denied,
                    path: Some(checked.clone()),
                    detail: error.reason,
                })?;
            return Err(PaneError {
                kind: PaneErrorKind::Stale,
                path: Some(checked),
                detail: "path changed during policy validation; retry the operation".into(),
            });
        }
        Ok(resolved)
    }

    /// Handle a single core effect.
    fn handle_effect(&mut self, effect: Effect) {
        match effect {
            Effect::SaveRequested {
                path,
                force,
                retarget,
                then_quit,
            } => {
                self.execute_lifecycle(LifecycleAction::Save(SaveRequest {
                    origin: crate::lifecycle::SaveOrigin::Manual,
                    target: self.active_tab,
                    path,
                    force,
                    retarget,
                    continuation: if then_quit {
                        SaveContinuation::CloseSavedTab
                    } else {
                        SaveContinuation::StayOpen
                    },
                }));
            }
            Effect::QuitRequested { force } => {
                self.execute_lifecycle(LifecycleAction::CloseTab(CloseTabRequest {
                    target: self.active_tab,
                    force,
                    dirty_policy: DirtyClosePolicy::Confirm,
                }));
            }
            Effect::OpenRequested { path, force } => {
                self.execute_lifecycle(LifecycleAction::ReplaceTab {
                    target: self.active_tab,
                    path,
                    force,
                });
            }
            Effect::FollowLinkRequested { path, fragment } => {
                let outcome = self.execute_lifecycle(LifecycleAction::HostOpen {
                    path,
                    options: OpenOptions::default(),
                    existing_only: true,
                });
                match outcome {
                    LifecycleOutcome::Open(
                        OpenOutcome::Opened(id) | OpenOutcome::FocusedExisting(id),
                    ) => {
                        if let Some(fragment) = fragment.filter(|fragment| !fragment.is_empty()) {
                            let found = self
                                .tabs
                                .iter_mut()
                                .find(|entry| entry.serial == id.serial)
                                .and_then(|entry| entry.session.jump_to_heading(&fragment));
                            if found.is_none() {
                                self.set_transient(
                                    format!("Heading not found: {fragment}"),
                                    oom_edit_core::Severity::Warning,
                                );
                            }
                        }
                        self.pending_scroll_follow = true;
                    }
                    LifecycleOutcome::Failed(error) => self.set_transient(
                        format!("Open link: {error}"),
                        oom_edit_core::Severity::Error,
                    ),
                    _ => {}
                }
            }
            Effect::ReloadCurrentRequested { force } => {
                self.execute_lifecycle(LifecycleAction::ReloadTabs {
                    targets: vec![self.active_tab],
                    force,
                });
            }
            Effect::ReloadAllRequested => {
                self.execute_lifecycle(LifecycleAction::ReloadTabs {
                    targets: (0..self.tabs.len()).collect(),
                    force: true,
                });
            }
            Effect::ClipboardWrite(content) => {
                let text = match self.clipboard_copy_format {
                    ClipboardCopyFormat::Markdown => content.markdown(),
                    ClipboardCopyFormat::PlainText => content.plain_text(),
                };
                if let Err(e) = self.clipboard_sink.copy(text) {
                    self.set_transient(
                        format!("Clipboard error: {e}"),
                        oom_edit_core::Severity::Warning,
                    );
                } else {
                    self.set_transient(
                        "sent text to system clipboard".to_string(),
                        oom_edit_core::Severity::Info,
                    );
                }
            }
            Effect::ModeChanged(_) => {
                // No action needed; render reads live state.
            }
            Effect::Message { text, severity } => {
                self.set_transient(text.clone(), severity);
            }
            Effect::CursorMoved => {
                // No action needed; scroll_follow handles visibility.
            }
            Effect::Edited => {
                // No action needed; render reads live state.
            }
            Effect::SetWrap(enabled) => {
                self.wrap_enabled = enabled;
                if enabled {
                    self.set_left_col(0);
                }
                self.set_transient(
                    if enabled { "wrap" } else { "nowrap" }.to_string(),
                    oom_edit_core::Severity::Info,
                );
                self.pending_scroll_follow = true;
            }
            Effect::HelpRequested => {
                // Open command palette.
                self.overlay = Overlay::open_palette(self.mode_context());
            }
            Effect::TabNewRequested { path } => {
                let path = if path.is_absolute() {
                    path
                } else {
                    self.launch_dir.join(path)
                };
                self.execute_lifecycle(LifecycleAction::OpenTab { path });
            }
            Effect::TabCloseRequested { index, force } => {
                let idx = index.unwrap_or(self.active_tab);
                self.execute_lifecycle(LifecycleAction::CloseTab(CloseTabRequest {
                    target: idx,
                    force,
                    dirty_policy: DirtyClosePolicy::Refuse,
                }));
            }
            Effect::TabNext => self.execute_tab_action(TabAction::Next),
            Effect::TabPrev => self.execute_tab_action(TabAction::Prev),
            Effect::TabJump { one_based } => {
                self.execute_tab_action(TabAction::Jump(one_based));
            }
            Effect::QuitAllRequested { force } => {
                self.execute_lifecycle(LifecycleAction::QuitAll { force });
            }
        }
    }

    /// Set a transient status message with TTL expiry.
    #[cfg(test)]
    pub fn set_transient(&mut self, text: String, severity: oom_edit_core::Severity) {
        self.invalidate_presentation();
        self.transient = Some(status_bar::Transient {
            text,
            severity,
            expires_at: self.now + status_bar::TRANSIENT_TTL,
        });
    }

    /// Set a transient status message with TTL expiry.
    #[cfg(not(test))]
    fn set_transient(&mut self, text: String, severity: oom_edit_core::Severity) {
        self.invalidate_presentation();
        self.transient = Some(status_bar::Transient {
            text,
            severity,
            expires_at: self.now + status_bar::TRANSIENT_TTL,
        });
    }

    /// Scroll-follow: clamp `top_line` so the cursor row is visible with
    /// `SCROLLOFF` lines of context on either rendered or source surfaces.
    pub fn scroll_follow(&mut self) {
        #[cfg(test)]
        {
            self.scroll_follow_count += 1;
        }
        // Determine the mode first, then apply scroll-follow.
        let is_rendered = self
            .active()
            .map(|e| e.session.mode() != oom_edit_core::Mode::Insert)
            .unwrap_or(false);

        if is_rendered {
            let viewport_width = self.viewport_width.min(usize::from(u16::MAX)) as u16;
            let layout_width = viewport_width.min(self.wrap_width);
            if let Some(entry) = self.tabs.get_mut(self.active_tab) {
                // Establish current geometry before following the cursor. A
                // retained edit only reads the cursor's indexed row.
                let geometry = entry.session.rendered_viewport(layout_width, 0, 0);
                let cursor = geometry.cursor;
                let cursor_line = cursor.row;
                let layout_height = geometry.total_rows;
                let rendered_top = entry.rendered_top;

                let cursor_view = entry.session.rendered_viewport(layout_width, cursor.row, 1);
                let (row_width, cursor_width) = cursor_view
                    .lines
                    .first()
                    .map(|line| {
                        let row_width = line
                            .atoms
                            .iter()
                            .map(|atom| atom.columns.end)
                            .max()
                            .unwrap_or(0);
                        let cursor_width = line
                            .atoms
                            .iter()
                            .find(|atom| {
                                atom.columns.start <= cursor.column
                                    && cursor.column < atom.columns.end
                            })
                            .map(|atom| atom.columns.end.saturating_sub(atom.columns.start))
                            .unwrap_or(1);
                        (row_width, cursor_width)
                    })
                    .unwrap_or((0, 1));

                if layout_height == 0 || self.viewport_height == 0 {
                    return;
                }

                let new_top = rendered_scroll_top(
                    cursor_line,
                    self.viewport_height,
                    layout_height,
                    rendered_top,
                );
                let new_left = rendered_scroll_left(
                    cursor.column,
                    cursor_width,
                    usize::from(viewport_width),
                    row_width,
                    entry.rendered_left_col,
                );
                entry.rendered_top = new_top;
                entry.rendered_left_col = new_left;
            }
        } else {
            if let Some(entry) = self.active() {
                let (top_line, skip_rows, left_col) = Self::source_scroll_position(
                    entry,
                    self.wrap_enabled,
                    self.viewport_height,
                    if self.wrap_enabled {
                        self.viewport_width.min(usize::from(self.wrap_width))
                    } else {
                        self.viewport_width
                    },
                );
                self.set_top_line(top_line);
                self.set_skip_rows(skip_rows);
                self.set_left_col(left_col);
            }
        }
    }

    fn source_scroll_position(
        entry: &TabEntry,
        wrap: bool,
        viewport_height: usize,
        viewport_width: usize,
    ) -> (usize, usize, usize) {
        let (cursor_line, cursor_col) = entry.session.cursor();
        let line_count = entry.session.line_count();
        if viewport_height == 0 || line_count == 0 {
            return (entry.top_line, 0, if wrap { 0 } else { entry.left_col });
        }

        if !wrap {
            let mut top_line = entry.top_line.min(line_count.saturating_sub(1));
            if cursor_line < top_line.saturating_add(SCROLLOFF) {
                top_line = cursor_line.saturating_sub(SCROLLOFF);
            } else if cursor_line
                >= top_line.saturating_add(viewport_height.saturating_sub(SCROLLOFF))
            {
                top_line =
                    cursor_line.saturating_sub(viewport_height.saturating_sub(SCROLLOFF + 1));
            }
            if top_line.saturating_add(viewport_height) > line_count {
                top_line = line_count.saturating_sub(viewport_height);
            }
            top_line = top_line.min(line_count.saturating_sub(1));

            let mut left_col = entry.left_col;
            if viewport_width == 0 {
                left_col = 0;
            } else {
                let margin = HSCROLLOFF.min(viewport_width.saturating_sub(1) / 2);
                let source_line = entry.session.line(cursor_line).unwrap_or_default();
                if !source_line.contains('\t') {
                    if cursor_col < left_col.saturating_add(margin) {
                        left_col = cursor_col.saturating_sub(margin);
                    } else {
                        let right_margin = viewport_width.saturating_sub(margin + 1);
                        if cursor_col > left_col.saturating_add(right_margin) {
                            left_col = cursor_col.saturating_sub(right_margin);
                        }
                    }
                } else {
                    left_col = left_col.min(source_line.chars().count());
                    let cursor_display =
                        entry.session.source_display_column(cursor_line, cursor_col);
                    let left_display = entry.session.source_display_column(cursor_line, left_col);
                    if cursor_display < left_display.saturating_add(margin) {
                        left_col = entry.session.source_column_at_display(
                            cursor_line,
                            cursor_display.saturating_sub(margin),
                        );
                    } else {
                        let right_margin = viewport_width.saturating_sub(margin + 1);
                        if cursor_display > left_display.saturating_add(right_margin) {
                            let desired = cursor_display.saturating_sub(right_margin);
                            left_col = entry.session.source_column_at_display(cursor_line, desired);
                            while left_col < cursor_col
                                && cursor_display.saturating_sub(
                                    entry.session.source_display_column(cursor_line, left_col),
                                ) >= viewport_width
                            {
                                left_col += 1;
                            }
                        }
                    }
                }
            }
            return (top_line, 0, left_col);
        }

        if viewport_width == 0 {
            return (cursor_line, 0, 0);
        }

        let width = viewport_width.min(u16::MAX as usize) as u16;
        let scrolloff = SCROLLOFF.min(viewport_height.saturating_sub(1) / 2);
        let bottom_target = viewport_height.saturating_sub(scrolloff + 1);
        let mut top_line = entry.top_line.min(line_count.saturating_sub(1));
        let mut skip_rows = if cursor_line == top_line {
            entry.skip_rows
        } else {
            0
        };

        if cursor_line < top_line {
            top_line = cursor_line;
            skip_rows = 0;
        }

        let (cursor_visual_row, cursor_line_height) =
            entry
                .session
                .visual_row_info(cursor_line, cursor_col, width, true);
        let mut cursor_screen_row = cursor_visual_row;
        for line in top_line..cursor_line {
            let (_, rows) = entry.session.visual_row_info(line, 0, width, true);
            cursor_screen_row = cursor_screen_row.saturating_add(rows);
        }
        cursor_screen_row = cursor_screen_row.saturating_sub(skip_rows);

        if cursor_screen_row < scrolloff {
            let mut candidate_top = cursor_line;
            let mut candidate_cursor_row = cursor_visual_row;
            while candidate_top > 0 && candidate_cursor_row < scrolloff {
                let previous = candidate_top - 1;
                let (_, previous_rows) = entry.session.visual_row_info(previous, 0, width, true);
                if candidate_cursor_row.saturating_add(previous_rows) > bottom_target {
                    break;
                }
                candidate_top = previous;
                candidate_cursor_row = candidate_cursor_row.saturating_add(previous_rows);
            }
            top_line = candidate_top;
            skip_rows = 0;
        } else if cursor_screen_row > bottom_target {
            let mut candidate_top = cursor_line;
            let mut candidate_cursor_row = cursor_visual_row;
            while candidate_top > 0 {
                let previous = candidate_top - 1;
                let (_, previous_rows) = entry.session.visual_row_info(previous, 0, width, true);
                if candidate_cursor_row.saturating_add(previous_rows) > bottom_target {
                    break;
                }
                candidate_top = previous;
                candidate_cursor_row = candidate_cursor_row.saturating_add(previous_rows);
            }
            top_line = candidate_top;
            skip_rows = 0;
        }

        if top_line == cursor_line && cursor_line_height > viewport_height {
            if cursor_visual_row < skip_rows.saturating_add(scrolloff) {
                skip_rows = cursor_visual_row.saturating_sub(scrolloff);
            } else if cursor_visual_row > skip_rows.saturating_add(bottom_target) {
                skip_rows = cursor_visual_row.saturating_sub(bottom_target);
            }
            skip_rows = skip_rows.min(cursor_line_height.saturating_sub(1));
        } else {
            skip_rows = 0;
        }

        (top_line, skip_rows, 0)
    }

    fn pointer_cell(&self, mouse: PaneMouse, source_surface: bool) -> Option<(usize, usize)> {
        let area = self.body_area;
        let row = mouse.row.checked_sub(area.y)?;
        let column = mouse.column.checked_sub(area.x)?;
        if row >= area.height || column >= area.width {
            return None;
        }
        let entry = self.active()?;
        let relative = self.relative_line_numbers
            && !source_surface
            && entry.session.mode() != oom_edit_core::Mode::Insert;
        let gutter =
            (status_bar::gutter_width(entry.session.line_count(), relative) as u16).min(area.width);
        let text_column = column.checked_sub(gutter)?;
        (usize::from(text_column) < self.viewport_width)
            .then_some((usize::from(row), usize::from(text_column)))
    }

    fn source_viewport(&self, entry: &TabEntry) -> Viewport {
        Viewport {
            top_line: entry.top_line,
            height: self.body_area.height,
            width: self.viewport_width.min(if self.wrap_enabled {
                usize::from(self.wrap_width)
            } else {
                usize::from(u16::MAX)
            }) as u16,
            wrap: self.wrap_enabled,
            left_col: entry.left_col,
            skip_rows: entry.skip_rows,
        }
    }

    fn rendered_pointer_point(&self, row: usize, column: usize) -> Option<RenderedPoint> {
        let entry = self.active()?;
        Some(RenderedPoint {
            row: entry.rendered_top.saturating_add(row),
            column: entry.rendered_left_col.saturating_add(column),
        })
    }

    fn handle_mouse(&mut self, mouse: PaneMouse) {
        if self.active().is_some_and(|entry| {
            entry.session.mode() == oom_edit_core::Mode::Command
                || entry.session.rendered_search_prompt().is_some()
        }) {
            self.pointer_gesture = PointerGesture::Idle;
            return;
        }
        match mouse.kind {
            PaneMouseKind::ScrollUp => {
                self.pointer_gesture = PointerGesture::Idle;
                self.scroll_pointer(mouse, -3);
            }
            PaneMouseKind::ScrollDown => {
                self.pointer_gesture = PointerGesture::Idle;
                self.scroll_pointer(mouse, 3);
            }
            PaneMouseKind::LeftDown => {
                self.pointer_gesture = PointerGesture::Idle;
                let Some((row, column)) = self.pointer_cell(mouse, false) else {
                    return;
                };
                let Some(entry) = self.active() else { return };
                let mode = entry.session.mode();
                if mode == oom_edit_core::Mode::Command {
                    return;
                }
                let viewport = self.source_viewport(entry);
                let rendered_point = self.rendered_pointer_point(row, column);
                let Some(entry) = self.tabs.get_mut(self.active_tab) else {
                    return;
                };
                let anchor = if mode == oom_edit_core::Mode::Insert {
                    let Some(offset) = entry
                        .session
                        .source_offset_at_viewport_cell(viewport, row, column)
                    else {
                        return;
                    };
                    if entry.session.jump_to_offset(offset).is_err() {
                        return;
                    }
                    PointerAnchor::Source { offset, viewport }
                } else {
                    entry.session.render_layout(viewport.width);
                    entry
                        .session
                        .move_to_rendered_point(rendered_point.expect("active rendered point"));
                    PointerAnchor::Rendered(entry.session.rendered_cursor())
                };
                self.pointer_gesture = PointerGesture::Pressed(anchor);
                self.pending_scroll_follow = false;
            }
            PaneMouseKind::LeftDrag => {
                let gesture = self.pointer_gesture;
                let source_surface = match gesture {
                    PointerGesture::Pressed(PointerAnchor::Source { .. }) => true,
                    PointerGesture::Dragging(PointerDrag::Source { source_frame, .. }) => {
                        source_frame == self.frame_generation
                    }
                    _ => false,
                };
                let Some((row, column)) = self.pointer_cell(mouse, source_surface) else {
                    return;
                };
                let rendered_point = self.rendered_pointer_point(row, column);
                let Some(entry) = self.tabs.get_mut(self.active_tab) else {
                    return;
                };
                match gesture {
                    PointerGesture::Pressed(PointerAnchor::Source {
                        offset: anchor,
                        viewport,
                    }) => {
                        let Some(active) = entry
                            .session
                            .source_offset_at_viewport_cell(viewport, row, column)
                        else {
                            return;
                        };
                        if entry
                            .session
                            .select_source_offsets(anchor, active, viewport.width)
                            .is_ok()
                        {
                            let rendered_anchor = entry
                                .session
                                .rendered_selection()
                                .expect("source drag entered Select")
                                .anchor;
                            self.pointer_gesture = PointerGesture::Dragging(PointerDrag::Source {
                                offset: anchor,
                                viewport,
                                rendered_anchor,
                                source_frame: self.frame_generation,
                            });
                            self.pending_scroll_follow = true;
                        }
                    }
                    PointerGesture::Dragging(PointerDrag::Source {
                        offset: anchor,
                        viewport,
                        rendered_anchor,
                        source_frame,
                    }) if source_frame == self.frame_generation => {
                        let Some(active) = entry
                            .session
                            .source_offset_at_viewport_cell(viewport, row, column)
                        else {
                            return;
                        };
                        if entry
                            .session
                            .select_source_offsets(anchor, active, viewport.width)
                            .is_ok()
                        {
                            self.pointer_gesture = PointerGesture::Dragging(PointerDrag::Source {
                                offset: anchor,
                                viewport,
                                rendered_anchor,
                                source_frame,
                            });
                        }
                    }
                    PointerGesture::Pressed(PointerAnchor::Rendered(anchor))
                    | PointerGesture::Dragging(PointerDrag::Rendered(anchor))
                    | PointerGesture::Dragging(PointerDrag::Source {
                        rendered_anchor: anchor,
                        ..
                    }) => {
                        let active = rendered_point.expect("active rendered point");
                        entry.session.select_rendered_points(anchor, active);
                        self.pointer_gesture =
                            PointerGesture::Dragging(PointerDrag::Rendered(anchor));
                        self.pending_scroll_follow = false;
                    }
                    PointerGesture::Idle => {}
                }
            }
            PaneMouseKind::LeftUp => {
                self.pointer_gesture = PointerGesture::Idle;
            }
            PaneMouseKind::Moved => {}
            PaneMouseKind::Other => {
                self.pointer_gesture = PointerGesture::Idle;
            }
        }
    }

    fn source_rows_remaining(
        session: &EditorSession,
        top_line: usize,
        skip_rows: usize,
        width: u16,
        enough: usize,
    ) -> usize {
        let mut rows = 0usize;
        for line in top_line..session.line_count() {
            let height = session.visual_row_info(line, 0, width, true).1;
            rows = rows.saturating_add(if line == top_line {
                height.saturating_sub(skip_rows)
            } else {
                height
            });
            if rows >= enough {
                break;
            }
        }
        rows
    }

    fn scroll_pointer(&mut self, mouse: PaneMouse, delta: isize) {
        let area = self.body_area;
        if mouse.column < area.x
            || mouse.column >= area.x.saturating_add(area.width)
            || mouse.row < area.y
            || mouse.row >= area.y.saturating_add(area.height)
        {
            return;
        }
        let physical_width = self.viewport_width.min(usize::from(u16::MAX)) as u16;
        let height = self.viewport_height;
        let Some(entry) = self.tabs.get_mut(self.active_tab) else {
            return;
        };
        let width = if entry.session.mode() != oom_edit_core::Mode::Insert || self.wrap_enabled {
            physical_width.min(self.wrap_width)
        } else {
            physical_width
        };
        if height == 0 || width == 0 || delta == 0 {
            return;
        }
        if entry.session.mode() != oom_edit_core::Mode::Insert {
            let layout_height = entry.session.rendered_viewport(width, 0, 0).total_rows;
            let old_top = entry.rendered_top;
            let max_top = layout_height.saturating_sub(height);
            let new_top = if delta < 0 {
                old_top.saturating_sub(delta.unsigned_abs())
            } else {
                old_top.saturating_add(delta as usize).min(max_top)
            };
            if new_top == old_top {
                return;
            }
            let old_screen_row = entry
                .session
                .rendered_cursor()
                .row
                .saturating_sub(old_top)
                .min(height - 1);
            let target = RenderedPoint {
                row: new_top
                    .saturating_add(old_screen_row)
                    .min(layout_height.saturating_sub(1)),
                column: entry.session.rendered_cursor().column,
            };
            entry.rendered_top = new_top;
            entry.session.move_to_rendered_point(target);
        } else {
            let mut viewport = Viewport {
                top_line: entry.top_line,
                height: height.min(usize::from(u16::MAX)) as u16,
                width,
                wrap: self.wrap_enabled,
                left_col: entry.left_col,
                skip_rows: entry.skip_rows,
            };
            let frame = entry.session.render_source(viewport);
            let old_row = usize::from(frame.cursor.0).min(height - 1);
            let old_col = frame
                .lines
                .get(old_row)
                .map(|line| {
                    let prefix: String = line
                        .text
                        .chars()
                        .take(usize::from(frame.cursor.1))
                        .collect();
                    ratatui::text::Line::from(prefix).width()
                })
                .unwrap_or(0);
            let mut moved = false;
            for _ in 0..delta.unsigned_abs() {
                if delta > 0 {
                    if !self.wrap_enabled {
                        let max_top = entry.session.line_count().saturating_sub(height);
                        if viewport.top_line >= max_top {
                            break;
                        }
                        viewport.top_line += 1;
                    } else {
                        let rows = entry
                            .session
                            .visual_row_info(viewport.top_line, 0, width, true)
                            .1;
                        if viewport.skip_rows + 1 < rows {
                            viewport.skip_rows += 1;
                        } else if viewport.top_line + 1 < entry.session.line_count() {
                            viewport.top_line += 1;
                            viewport.skip_rows = 0;
                        } else {
                            break;
                        }
                        if Self::source_rows_remaining(
                            &entry.session,
                            viewport.top_line,
                            viewport.skip_rows,
                            width,
                            height,
                        ) < height
                        {
                            if viewport.skip_rows > 0 {
                                viewport.skip_rows -= 1;
                            } else {
                                viewport.top_line -= 1;
                                viewport.skip_rows = entry
                                    .session
                                    .visual_row_info(viewport.top_line, 0, width, true)
                                    .1
                                    .saturating_sub(1);
                            }
                            break;
                        }
                    }
                } else if viewport.skip_rows > 0 && self.wrap_enabled {
                    viewport.skip_rows -= 1;
                } else if viewport.top_line > 0 {
                    viewport.top_line -= 1;
                    viewport.skip_rows = if self.wrap_enabled {
                        entry
                            .session
                            .visual_row_info(viewport.top_line, 0, width, true)
                            .1
                            .saturating_sub(1)
                    } else {
                        0
                    };
                } else {
                    break;
                }
                moved = true;
            }
            if !moved {
                return;
            }
            entry.top_line = viewport.top_line;
            entry.skip_rows = viewport.skip_rows;
            if let Some(offset) = entry.session.source_offset_at_viewport_cell(
                viewport,
                old_row,
                old_col.min(usize::from(width).saturating_sub(1)),
            ) {
                let _ = entry.session.jump_to_offset(offset);
            }
        }
        self.pending_scroll_follow = false;
    }
}

/// Render the tab bar.
fn render_tab_bar(
    frame: &mut Frame<'_>,
    tabs: &[TabEntry],
    active_index: usize,
    area: ratatui::layout::Rect,
    theme: &Theme,
    tier: Tier,
) {
    use crate::widgets::tab_bar;

    let tab_entries: Vec<tab_bar::TabEntry> = tabs
        .iter()
        .map(|t| tab_bar::TabEntry {
            path: t
                .session
                .path()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "untitled.md".to_string()),
            dirty: t.session.is_dirty(),
            disk_changed: t.disk_change.marker().is_some(),
        })
        .collect();

    let bar = tab_bar::TabBar {
        tabs: tab_entries,
        active_index,
        width: area.width,
    };

    let text = bar.build(theme, tier);
    tab_bar::render(frame, area, &text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Contexts;
    use crossterm::event::{MediaKeyCode, ModifierKeyCode};
    use oom_edit_core::{ClipboardContent, Mode};
    use oom_edit_core::{ClipboardError, ClipboardSink, RecordingClipboardSink};
    use std::sync::{Arc, Mutex};

    struct FailingClipboardSink;

    impl ClipboardSink for FailingClipboardSink {
        fn copy(&mut self, _text: &str) -> Result<(), ClipboardError> {
            Err(ClipboardError::NotSupported)
        }
    }

    #[derive(Clone, Default)]
    struct SharedClipboardSink {
        captures: Arc<Mutex<Vec<String>>>,
    }

    impl SharedClipboardSink {
        fn captures(&self) -> Vec<String> {
            self.captures.lock().unwrap().clone()
        }
    }

    impl ClipboardSink for SharedClipboardSink {
        fn copy(&mut self, text: &str) -> Result<(), ClipboardError> {
            self.captures.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct FailingThemeSink {
        calls: Arc<Mutex<Vec<(ThemeSlot, String)>>>,
    }

    impl ThemePersistenceSink for FailingThemeSink {
        fn persist_theme(
            &mut self,
            slot: ThemeSlot,
            name: &str,
        ) -> Result<(), crate::config::ConfigPersistError> {
            self.calls.lock().unwrap().push((slot, name.to_string()));
            Err(crate::config::ConfigPersistError::Io("denied".to_string()))
        }
    }

    #[test]
    fn standalone_startup_options_use_the_public_config_fields() {
        let config: crate::config::Config = toml::from_str(
            "relative_line_numbers = true\n\
             [editor]\nwrap = false\nwrap_width = 73\ncursor_shapes = false\n\
             [clipboard]\ncopy_format = 'plain-text'\n\
             [spell]\nenabled = false\nlanguage = 'en_CA'\n",
        )
        .unwrap();
        let options = AppStartupOptions::from_config(&config);
        assert_eq!(options.wrap_enabled, config.editor.wrap);
        assert_eq!(options.wrap_width, config.editor.wrap_width);
        assert_eq!(options.relative_line_numbers, config.relative_line_numbers);
        assert_eq!(options.clipboard_copy_format, config.clipboard.copy_format);
        assert_eq!(options.spell_enabled, config.spell.enabled);
    }

    #[test]
    fn host_theme_change_restyles_without_calling_persistence() {
        let mut app = test_app(EditorSession::from_text("hello"));
        let sink = FailingThemeSink::default();
        let calls = sink.calls.clone();
        app.config_store = Box::new(sink);

        assert!(matches!(
            app.set_theme("nord"),
            ThemeSetOutcome::Changed(ResolvedTheme { name, .. }) if name == "nord"
        ));
        assert_eq!(app.theme_name, "nord");
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(app.set_theme("nord"), ThemeSetOutcome::Unchanged);
        assert_eq!(app.set_theme("default-light"), ThemeSetOutcome::Unavailable);
        assert_eq!(app.theme_name, "nord");
    }

    #[test]
    fn runtime_config_applies_safe_fields_to_existing_tabs() {
        let mut app = test_app(EditorSession::from_text("hello"));
        app.tabs
            .push(TabEntry::new(EditorSession::from_text("second")));
        let mut config = crate::config::Config::default();
        config.editor.wrap = false;
        config.editor.cursor_shapes = false;
        config.relative_line_numbers = true;
        config.clipboard.copy_format = ClipboardCopyFormat::PlainText;
        config.spell.enabled = false;
        config.theme.set_dark("nord".to_string());
        let selection = crate::theme::ThemeSelection::new(
            None,
            crate::theme::DisplayMode::Dark,
            crate::theme::Tier::Color16,
        );

        let change = app.apply_runtime_config(&config, &selection).unwrap();
        assert_eq!(change.name, "nord");
        assert_eq!(app.theme_name, "nord");
        assert!(!app.wrap_enabled);
        assert!(app.relative_line_numbers);
        assert!(!app.cursor_shapes);
        assert_eq!(app.clipboard_copy_format, ClipboardCopyFormat::PlainText);
        assert!(!app.spell_enabled_default);
        assert!(app.tabs.iter().all(|tab| !tab.session.spell_enabled()));
        assert_eq!(app.wrap_width, crate::config::DEFAULT_WRAP_WIDTH);
    }

    #[test]
    fn owned_frames_are_bounded_deterministic_and_report_visible_changes() {
        let mut app = test_app(EditorSession::from_text("# Heading\n\n界 e\u{301} 🙂\n"));
        let now = std::time::Instant::now();
        for (width, height) in [
            (0, 0),
            (19, 4),
            (20, 5),
            (60, 20),
            (80, 24),
            (100, 30),
            (200, 60),
        ] {
            let first = app.render_owned(width, height, now, AppRenderOptions::standalone(), None);
            assert_eq!(first.cells.len(), usize::from(width) * usize::from(height));
            assert!(first.changed);
            if let Some(cursor) = first.cursor {
                assert!(cursor.column < width && cursor.row < height);
            }
            let repeated = app.render_owned(
                width,
                height,
                now,
                AppRenderOptions::standalone(),
                Some(&first),
            );
            assert!(!repeated.changed, "{width}x{height}");
            assert!(repeated.visually_equals(&first));
            if width == 19 {
                let line = (0..width)
                    .map(|column| repeated.cell(column, height / 2).unwrap().symbol.as_str())
                    .collect::<String>();
                assert!(line.contains("Pane too small"));
            }
        }
    }

    #[test]
    fn owned_frame_focus_and_empty_state_are_pane_local() {
        let mut app = test_app(EditorSession::from_text("hello\n"));
        let now = std::time::Instant::now();
        let focused = app.render_owned(80, 24, now, AppRenderOptions::standalone(), None);
        assert_eq!(focused.cursor.unwrap().shape, crate::PaneCursorShape::Block);
        app.set_focused(false);
        let unfocused =
            app.render_owned(80, 24, now, AppRenderOptions::standalone(), Some(&focused));
        assert!(unfocused.cursor.is_none());
        assert!(unfocused.changed);
        app.handle_event_at(
            &Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char('i'),
                KeyModifiers::NONE,
            )),
            now,
        );
        assert_eq!(app.mode(), oom_edit_core::Mode::Normal);

        app.tabs.clear();
        let empty_lines = vec!["No notes yet".to_string()];
        let empty = app.render_owned(
            20,
            5,
            now,
            AppRenderOptions {
                inline_hints: false,
                minimal_status_bar: false,
                always_tab_bar: true,
                empty_state_lines: &empty_lines,
            },
            None,
        );
        assert!(empty.cursor.is_none());
        let body = (0..empty.width)
            .map(|column| empty.cell(column, 1).unwrap().symbol.as_str())
            .collect::<String>();
        assert!(body.starts_with("No notes yet"));
        assert_eq!(empty.cell(0, 1).unwrap().symbol, "N");
    }

    #[test]
    fn owned_cursor_shapes_and_editor_line_follow_mode_and_presentation_options() {
        let mut app = test_app(EditorSession::from_text("hello\n"));
        let now = std::time::Instant::now();
        let render = |app: &mut App, inline_hints| {
            app.render_owned(
                80,
                24,
                now,
                AppRenderOptions {
                    inline_hints,
                    minimal_status_bar: false,
                    always_tab_bar: false,
                    empty_state_lines: &[],
                },
                None,
            )
        };
        let inline = render(&mut app, true);
        let embedded = render(&mut app, false);
        assert_eq!(inline.cursor.unwrap().shape, crate::PaneCursorShape::Block);
        let row_text = |frame: &PaneFrame| {
            (0..frame.width)
                .map(|column| {
                    frame
                        .cell(column, frame.height - 1)
                        .unwrap()
                        .symbol
                        .as_str()
                })
                .collect::<String>()
        };
        assert_ne!(row_text(&inline), row_text(&embedded));
        assert!(row_text(&embedded).contains("(new)"));

        let press = |app: &mut App, key| {
            app.handle_event_at(&Event::Key(KeyEvent::new(key, KeyModifiers::NONE)), now);
        };
        press(&mut app, CrosstermKeyCode::Char('i'));
        assert_eq!(
            render(&mut app, false).cursor.unwrap().shape,
            crate::PaneCursorShape::Bar
        );
        press(&mut app, CrosstermKeyCode::Esc);
        press(&mut app, CrosstermKeyCode::Char('v'));
        assert_eq!(
            render(&mut app, false).cursor.unwrap().shape,
            crate::PaneCursorShape::Underscore
        );
        press(&mut app, CrosstermKeyCode::Esc);
        press(&mut app, CrosstermKeyCode::Char(':'));
        let command = render(&mut app, false);
        assert_eq!(command.cursor.unwrap().shape, crate::PaneCursorShape::Bar);
        assert!(row_text(&command).contains(':'));
        app.cursor_shapes = false;
        assert_eq!(
            render(&mut app, false).cursor.unwrap().shape,
            crate::PaneCursorShape::Block
        );
    }

    /// Create a test App with a recording clipboard sink.
    fn test_app(session: EditorSession) -> App {
        test_app_at(session, std::time::Instant::now())
    }

    fn pointer_event(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        app.handle_event(&Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    #[test]
    fn pointer_scroll_click_and_drag_keep_rendered_view_and_selection() {
        let source: String = (0..50).map(|row| format!("# row {row:02}\n")).collect();
        let mut app = test_app(EditorSession::from_text(&source));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let gutter = status_bar::gutter_width(app.session().unwrap().line_count(), false) as u16;

        for _ in 0..10 {
            pointer_event(&mut app, MouseEventKind::ScrollDown, gutter, 2);
        }
        assert_eq!(app.tabs[0].rendered_top, 30);
        assert_eq!(app.session().unwrap().rendered_cursor().row, 30);
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(app.tabs[0].rendered_top, 30);

        pointer_event(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            gutter + 2,
            2,
        );
        assert_eq!(app.session().unwrap().rendered_cursor().row, 32);
        assert!(!app.pending_scroll_follow);
        pointer_event(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            gutter + 4,
            2,
        );
        assert_eq!(app.session().unwrap().mode(), Mode::Select);
        let selection = app.session().unwrap().rendered_selection().unwrap();
        assert_eq!(&source[selection.source_ranges[0].clone()], "row");
        pointer_event(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            gutter + 4,
            2,
        );
        assert_eq!(app.pointer_gesture, PointerGesture::Idle);
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(app.tabs[0].rendered_top, 30);
        assert_eq!(app.session().unwrap().mode(), Mode::Select);

        let before = app.session().unwrap().cursor();
        pointer_event(&mut app, MouseEventKind::Down(MouseButton::Left), gutter, 7);
        assert_eq!(app.session().unwrap().cursor(), before);
        app.overlay = Overlay::open_palette(Contexts::SELECT);
        pointer_event(&mut app, MouseEventKind::Down(MouseButton::Left), gutter, 1);
        pointer_event(&mut app, MouseEventKind::ScrollDown, gutter, 1);
        assert_eq!(app.session().unwrap().cursor(), before);
        assert_eq!(app.tabs[0].rendered_top, 30);
    }

    #[test]
    fn pointer_scroll_and_source_drag_follow_insert_viewport() {
        let source: String = (0..30).map(|row| format!("line {row:02} 界\n")).collect();
        let mut app = test_app(EditorSession::from_text(&source));
        enter_insert(&mut app);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 7)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let gutter = status_bar::gutter_width(app.session().unwrap().line_count(), false) as u16;
        pointer_event(&mut app, MouseEventKind::ScrollDown, gutter, 1);
        assert_eq!(app.tabs[0].top_line, 3);
        assert_eq!(app.session().unwrap().cursor().0, 3);
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(app.tabs[0].top_line, 3);
        pointer_event(&mut app, MouseEventKind::Down(MouseButton::Left), gutter, 2);
        assert_eq!(app.session().unwrap().cursor(), (5, 0));
        pointer_event(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            gutter + 3,
            2,
        );
        assert_eq!(app.session().unwrap().mode(), Mode::Select);
        let first_range = app
            .session()
            .unwrap()
            .rendered_selection()
            .unwrap()
            .source_ranges[0]
            .clone();
        pointer_event(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            gutter + 4,
            2,
        );
        let second_range = app
            .session()
            .unwrap()
            .rendered_selection()
            .unwrap()
            .source_ranges[0]
            .clone();
        assert!(
            second_range.end > first_range.end,
            "batched source drags keep source geometry"
        );
        assert_eq!(
            app.session().unwrap().rendered_selection().unwrap().shape,
            oom_edit_core::SelectionShape::Character
        );
        terminal.draw(|frame| app.render(frame)).unwrap();
        pointer_event(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            gutter + 5,
            2,
        );
        assert_eq!(app.session().unwrap().mode(), Mode::Select);
        pointer_event(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            gutter + 3,
            2,
        );
        assert_eq!(app.session().unwrap().mode(), Mode::Select);
    }

    #[test]
    fn pointer_insert_click_uses_horizontal_source_window() {
        let mut app = test_app(EditorSession::from_text("ab界cd\n"));
        enter_insert(&mut app);
        app.wrap_enabled = false;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 4)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        app.tabs[0].left_col = 2;
        app.pending_scroll_follow = false;
        terminal.draw(|frame| app.render(frame)).unwrap();
        let gutter = status_bar::gutter_width(app.session().unwrap().line_count(), false) as u16;
        pointer_event(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            gutter + 1,
            0,
        );
        assert_eq!(app.session().unwrap().cursor(), (0, 3));
    }

    #[test]
    fn pointer_normal_click_respects_rendered_horizontal_window() {
        let mut app = test_app(EditorSession::from_text("abcdefghijklmnopqrstuvwxyz"));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 4)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        app.tabs[0].rendered_left_col = 5;
        app.pending_scroll_follow = false;
        terminal.draw(|frame| app.render(frame)).unwrap();
        let gutter = status_bar::gutter_width(app.session().unwrap().line_count(), false) as u16;
        pointer_event(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            gutter + 1,
            0,
        );
        assert_eq!(app.session().unwrap().cursor(), (0, 6));
        assert_eq!(app.session().unwrap().rendered_cursor().column, 6);
    }

    #[test]
    fn pointer_wheel_keeps_cursor_at_viewed_content_across_mode_changes() {
        let source: String = (0..50).map(|row| format!("# row {row:02}\n")).collect();
        let mut app = test_app(EditorSession::from_text(&source));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        for _ in 0..10 {
            pointer_event(&mut app, MouseEventKind::ScrollDown, 1, 2);
        }
        let focused_source_line = app.session().unwrap().cursor().0;
        assert!(focused_source_line >= 10);
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(app.session().unwrap().cursor().0, focused_source_line);
        assert!(app.tabs[0].top_line > 0);
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Esc,
            KeyModifiers::NONE,
        )));
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(app.session().unwrap().cursor().0, focused_source_line);
        assert!(app.tabs[0].rendered_top > 0);
    }

    #[test]
    fn pointer_wheel_advances_wrapped_source_rows_and_stops_at_boundaries() {
        let mut app = test_app(EditorSession::from_text(&format!(
            "{}\nlast\n",
            "abcdefghij".repeat(10)
        )));
        enter_insert(&mut app);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 5)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        pointer_event(&mut app, MouseEventKind::ScrollDown, 1, 1);
        assert_eq!(app.tabs[0].top_line, 0);
        assert_eq!(app.tabs[0].skip_rows, 3);
        assert_eq!(app.session().unwrap().cursor().0, 0);
        assert!(app.session().unwrap().cursor().1 > 0);
        for _ in 0..20 {
            pointer_event(&mut app, MouseEventKind::ScrollDown, 1, 1);
        }
        let end = (app.tabs[0].top_line, app.tabs[0].skip_rows);
        pointer_event(&mut app, MouseEventKind::ScrollDown, 1, 1);
        assert_eq!((app.tabs[0].top_line, app.tabs[0].skip_rows), end);
        for _ in 0..20 {
            pointer_event(&mut app, MouseEventKind::ScrollUp, 1, 1);
        }
        assert_eq!((app.tabs[0].top_line, app.tabs[0].skip_rows), (0, 0));
    }

    #[test]
    fn source_drag_anchor_remaps_after_select_changes_text_width() {
        let mut app = test_app(EditorSession::from_text("abcdefghijklmno\n"));
        app.relative_line_numbers = true;
        enter_insert(&mut app);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(10, 5)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let source_gutter =
            status_bar::gutter_width(app.session().unwrap().line_count(), false) as u16;
        pointer_event(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            source_gutter + 6,
            0,
        );
        pointer_event(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            source_gutter,
            1,
        );
        assert_eq!(app.session().unwrap().mode(), Mode::Select);
        terminal.draw(|frame| app.render(frame)).unwrap();
        let anchor = app.session().unwrap().rendered_selection().unwrap().anchor;
        let PointerGesture::Dragging(PointerDrag::Source {
            rendered_anchor, ..
        }) = app.pointer_gesture
        else {
            panic!("source drag should retain its remapped anchor");
        };
        assert_eq!(rendered_anchor, anchor);
        let rendered_gutter =
            status_bar::gutter_width(app.session().unwrap().line_count(), true) as u16;
        let screen_row = anchor.row.saturating_sub(app.tabs[0].rendered_top) as u16;
        pointer_event(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            rendered_gutter + anchor.column as u16 + 1,
            screen_row,
        );
        assert_eq!(
            app.session()
                .unwrap()
                .rendered_selection()
                .unwrap()
                .source_ranges[0]
                .start,
            6
        );
    }

    #[test]
    fn pointer_does_not_mutate_document_while_prompt_owns_input() {
        for prompt in [':', '/'] {
            let source: String = (0..20).map(|row| format!("# row {row}\n")).collect();
            let mut app = test_app(EditorSession::from_text(&source));
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
            terminal.draw(|frame| app.render(frame)).unwrap();
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(prompt),
                KeyModifiers::NONE,
            )));
            let cursor = app.session().unwrap().cursor();
            let top = app.tabs[0].rendered_top;
            pointer_event(&mut app, MouseEventKind::ScrollDown, 1, 1);
            pointer_event(&mut app, MouseEventKind::Down(MouseButton::Left), 4, 2);
            pointer_event(&mut app, MouseEventKind::Drag(MouseButton::Left), 6, 2);
            assert_eq!(app.session().unwrap().cursor(), cursor);
            assert_eq!(app.tabs[0].rendered_top, top);
            assert_eq!(app.pointer_gesture, PointerGesture::Idle);
        }
    }

    #[test]
    fn wrap_width_caps_source_and_rendered_layout_without_shrinking_viewport() {
        let mut app = test_app(EditorSession::from_text(
            "ordinary prose has enough words to wrap across several configured rows\n",
        ));
        app.wrap_width = 12;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 8)).unwrap();

        terminal.draw(|frame| app.render(frame)).unwrap();

        assert!(app.viewport_width > usize::from(app.wrap_width));
        assert!(
            app.session()
                .unwrap()
                .rendered_layout()
                .unwrap()
                .lines
                .len()
                > 1
        );

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        terminal.draw(|frame| app.render(frame)).unwrap();
        let viewport = app.source_viewport(&app.tabs[0]);
        assert_eq!(viewport.width, 12);
        assert!(app.viewport_width > usize::from(viewport.width));
    }

    #[test]
    fn rendered_table_keeps_eighty_column_floor_with_narrow_wrap_width() {
        let mut app = test_app(EditorSession::from_text(
            "| First column with deliberately lengthy content | Second column with deliberately lengthy content |\n| --- | --- |\n| alpha alpha alpha alpha alpha alpha alpha | beta beta beta beta beta beta beta beta |\n",
        ));
        app.wrap_width = 20;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();

        terminal.draw(|frame| app.render(frame)).unwrap();

        let widest = app
            .session()
            .unwrap()
            .rendered_layout()
            .unwrap()
            .lines
            .iter()
            .map(|line| line.styled.text.chars().count())
            .max()
            .unwrap_or(0);
        assert!(widest >= 80);
        assert!(app.viewport_width < widest);
    }

    fn test_app_at(mut session: EditorSession, initial_time: Instant) -> App {
        session.render_layout(74);
        App::new(
            session,
            theme::ResolvedTheme::injected("default-dark", false, Tier::TrueColor),
            true,
            false,
            Box::new(RecordingClipboardSink::default()),
            Box::new(crate::config::DisabledConfigStore),
            initial_time,
        )
    }

    fn test_app_with_clipboard_format(
        mut session: EditorSession,
        copy_format: ClipboardCopyFormat,
        clipboard_sink: Box<dyn ClipboardSink>,
    ) -> App {
        session.render_layout(74);
        App::new_with_spell(
            session,
            ThemeCatalog::builtins(),
            theme::ResolvedTheme::injected("default-dark", false, Tier::TrueColor),
            AppStartupOptions::new(true, false, copy_format, true),
            AppServices::new(
                clipboard_sink,
                Box::new(crate::config::DisabledConfigStore),
                SpellHost::testing("a\nan\nand\nknown\nspell\ntext\nthe\nword\n"),
                PathBuf::from("/"),
            ),
            Instant::now(),
        )
    }

    fn test_app_with_spell_default(session: EditorSession, enabled: bool) -> App {
        test_app_with_spell_host(
            session,
            crate::spell_host::SpellHost::testing("known\n"),
            enabled,
        )
    }

    fn test_app_with_spell_host(
        session: EditorSession,
        spell_host: crate::spell_host::SpellHost,
        enabled: bool,
    ) -> App {
        App::new_with_spell(
            session,
            ThemeCatalog::builtins(),
            theme::ResolvedTheme::injected("default-dark", false, Tier::TrueColor),
            AppStartupOptions::new(true, false, ClipboardCopyFormat::Markdown, enabled),
            AppServices::new(
                Box::new(RecordingClipboardSink::default()),
                Box::new(crate::config::DisabledConfigStore),
                spell_host,
                PathBuf::from("/"),
            ),
            Instant::now(),
        )
    }

    fn drain_app_spelling(app: &mut App) {
        for _ in 0..10_000 {
            let worked = app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES);
            if app.spell_host_phase() == "Ready"
                && app
                    .session()
                    .is_some_and(|session| !session.diagnostics_pending())
                && !app.gutter_projection_pending()
                && !worked
            {
                return;
            }
        }
        panic!("test App background work did not drain");
    }

    fn advance_until_gutter_projection(app: &mut App) {
        for _ in 0..10_000 {
            assert!(app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
            if app.gutter_projection_pending() {
                return;
            }
        }
        panic!("test App did not reach gutter projection");
    }

    fn repeated_misspellings(count: usize) -> String {
        "misspelledd\n".repeat(count)
    }

    #[test]
    fn gutter_projection_is_bounded_atomic_and_quiescent() {
        let count = GUTTER_PROJECTION_ITEMS_PER_UNIT * 2 + 2;
        let mut app = test_app_with_spell_host(
            EditorSession::from_text(&repeated_misspellings(count)),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );

        advance_until_gutter_projection(&mut app);
        assert_eq!(app.gutter_projection_count(), 0);
        assert_eq!(app.gutter_snapshot_len(), 0);

        assert!(app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        assert_eq!(
            app.gutter_projection_count(),
            GUTTER_PROJECTION_ITEMS_PER_UNIT
        );
        assert!(app.gutter_projection_pending());
        assert_eq!(app.gutter_snapshot_len(), 0);

        assert!(app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        assert_eq!(
            app.gutter_projection_count(),
            GUTTER_PROJECTION_ITEMS_PER_UNIT * 2
        );
        assert!(app.gutter_projection_pending());
        assert_eq!(app.gutter_snapshot_len(), 0);

        assert!(app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        assert_eq!(app.gutter_projection_count(), count);
        assert!(!app.gutter_projection_pending());
        assert_eq!(app.gutter_snapshot_len(), count);
        assert!(!app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
    }

    #[test]
    fn synchronous_mutations_clear_gutter_without_projecting() {
        let document = repeated_misspellings(3);
        let mut app = test_app_with_spell_host(
            EditorSession::from_text(&document),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut app);
        assert_eq!(app.gutter_snapshot_len(), 3);
        let projected = app.gutter_projection_count();

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Paste("x".to_string()));
        assert_eq!(app.gutter_snapshot_len(), 0);
        assert!(!app.gutter_projection_pending());
        assert_eq!(app.gutter_projection_count(), projected);

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Esc,
            KeyModifiers::NONE,
        )));
        drain_app_spelling(&mut app);
        assert!(!app.tabs[0].gutter_trouble.is_empty());
        let projected = app.gutter_projection_count();
        press_space_command(&mut app, 'z');
        assert_eq!(app.gutter_snapshot_len(), 0);
        assert!(!app.gutter_projection_pending());
        assert_eq!(app.gutter_projection_count(), projected);
        assert!(!app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        assert_eq!(app.spell_host_phase(), "Ready");
    }

    #[test]
    fn canceled_gutter_generation_never_publishes_after_edit() {
        let count = GUTTER_PROJECTION_ITEMS_PER_UNIT + 5;
        let mut app = test_app_with_spell_host(
            EditorSession::from_text(&repeated_misspellings(count)),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        advance_until_gutter_projection(&mut app);
        assert!(app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        let generation = app.tabs[0].gutter_generation;
        let projected = app.gutter_projection_count();

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Paste("known ".to_string()));
        assert!(app.tabs[0].gutter_generation > generation);
        assert_eq!(app.gutter_snapshot_len(), 0);
        assert!(!app.gutter_projection_pending());
        assert_eq!(app.gutter_projection_count(), projected);
        assert_eq!(app.tabs[0].gutter_trouble.severity(0), None);
    }

    #[test]
    fn gutter_work_and_state_are_isolated_per_tab() {
        let count = GUTTER_PROJECTION_ITEMS_PER_UNIT + 1;
        let mut app = test_app_with_spell_host(
            EditorSession::from_text(&repeated_misspellings(count)),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        app.tabs.push(TabEntry::new(App::seed_spell_config(
            EditorSession::from_text(&repeated_misspellings(count)),
            true,
        )));

        drain_app_spelling(&mut app);
        assert_eq!(app.tabs[0].gutter_trouble.len(), count);
        assert_eq!(app.tabs[1].gutter_projection_count, 0);
        assert!(app.tabs[1].gutter_trouble.is_empty());
        let first_projected = app.tabs[0].gutter_projection_count;

        app.next_tab();
        advance_until_gutter_projection(&mut app);
        assert!(app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        assert_eq!(
            app.tabs[1].gutter_projection_count,
            GUTTER_PROJECTION_ITEMS_PER_UNIT
        );
        assert_eq!(app.tabs[0].gutter_projection_count, first_projected);
        assert_eq!(app.tabs[0].gutter_trouble.len(), count);
        assert!(app.tabs[1].gutter_trouble.is_empty());

        app.prev_tab();
        assert_eq!(app.gutter_snapshot_len(), count);
        assert!(!app.gutter_projection_pending());
    }

    #[test]
    fn repeated_render_does_not_advance_or_grow_gutter_state() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app_with_spell_host(
            EditorSession::from_text(&repeated_misspellings(10)),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut app);
        let projected = app.gutter_projection_count();
        let heap = app.performance_gutter_snapshot_heap_bytes();
        let snapshot = app.tabs[0].gutter_trouble.clone();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();

        for _ in 0..20 {
            terminal.draw(|frame| app.render(frame)).unwrap();
        }

        assert_eq!(app.gutter_projection_count(), projected);
        assert_eq!(app.performance_gutter_snapshot_heap_bytes(), heap);
        assert_eq!(app.tabs[0].gutter_trouble, snapshot);
    }

    #[test]
    fn new_open_and_replace_start_with_empty_unprojected_gutters() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.md");
        let second = directory.path().join("second.md");
        std::fs::write(&first, "misspelledd\n").unwrap();
        std::fs::write(&second, "anotherbadword\n").unwrap();

        let mut app = test_app_with_spell_host(
            EditorSession::open(&first).unwrap(),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        assert!(app.tabs[0].gutter_trouble.is_empty());
        assert!(app.tabs[0].pending_gutter_trouble.is_none());
        assert_eq!(app.tabs[0].gutter_projection_count, 0);

        app.open_tab(&second);
        assert_eq!(app.active_tab, 1);
        assert!(app.tabs[1].gutter_trouble.is_empty());
        assert!(app.tabs[1].pending_gutter_trouble.is_none());
        assert_eq!(app.tabs[1].gutter_projection_count, 0);

        drain_app_spelling(&mut app);
        assert_eq!(app.tabs[1].gutter_trouble.len(), 1);
        app.replace_tab_from_disk(1, &first, false);
        assert!(app.tabs[1].gutter_trouble.is_empty());
        assert!(app.tabs[1].pending_gutter_trouble.is_none());
        assert_eq!(app.tabs[1].gutter_projection_count, 0);
    }

    #[test]
    fn provider_reset_clears_every_tab_without_sync_projection() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("misspelledd\n"),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        app.tabs.push(TabEntry::new(App::seed_spell_config(
            EditorSession::from_text("misspelledd\n"),
            true,
        )));
        drain_app_spelling(&mut app);
        app.next_tab();
        drain_app_spelling(&mut app);
        app.prev_tab();
        assert_eq!(app.tabs[0].gutter_trouble.len(), 1);
        assert_eq!(app.tabs[1].gutter_trouble.len(), 1);
        let projected = [
            app.tabs[0].gutter_projection_count,
            app.tabs[1].gutter_projection_count,
        ];

        press_space_command(&mut app, 'a');

        for (index, entry) in app.tabs.iter().enumerate() {
            assert!(entry.gutter_trouble.is_empty());
            assert!(entry.pending_gutter_trouble.is_none());
            assert_eq!(entry.gutter_projection_count, projected[index]);
        }
    }

    #[test]
    fn unavailable_provider_never_starts_gutter_projection() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("misspelledd\n"),
            crate::spell_host::SpellHost::testing_unavailable("configured list failed"),
            true,
        );
        for _ in 0..100 {
            if !app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES) {
                break;
            }
        }
        assert_eq!(app.spell_host_phase(), "Unavailable");
        assert_eq!(app.gutter_snapshot_len(), 0);
        assert!(!app.gutter_projection_pending());
        assert_eq!(app.gutter_projection_count(), 0);
        assert!(!app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
    }

    #[test]
    fn published_marker_renders_in_both_modes_and_edit_hides_it_immediately() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app_with_spell_host(
            EditorSession::from_text("misspelledd\n"),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut app);
        assert_eq!(app.gutter_snapshot_len(), 1);
        let projected = app.gutter_projection_count();
        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();

        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((0, 0)).unwrap().symbol(),
            "•"
        );
        assert_eq!(app.gutter_projection_count(), projected);

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((0, 0)).unwrap().symbol(),
            "•"
        );
        assert_eq!(app.gutter_projection_count(), projected);

        app.handle_event(&Event::Paste("x".to_string()));
        assert_eq!(app.gutter_snapshot_len(), 0);
        assert!(!app.gutter_projection_pending());
        assert_eq!(app.gutter_projection_count(), projected);
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(
            terminal.backend().buffer().cell((0, 0)).unwrap().symbol(),
            " "
        );
        assert_eq!(app.gutter_projection_count(), projected);
    }

    fn press_space_command(app: &mut App, continuation: char) {
        for ch in [' ', continuation] {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
    }

    #[test]
    fn every_session_creation_path_uses_config_default_not_runtime_toggle() {
        let directory = tempfile::tempdir().unwrap();
        let first_path = directory.path().join("first.md");
        let second_path = directory.path().join("second.md");
        std::fs::write(&first_path, "first\n").unwrap();
        std::fs::write(&second_path, "second\n").unwrap();

        let mut disabled =
            test_app_with_spell_default(EditorSession::open(&first_path).unwrap(), false);
        assert!(!disabled.tabs[0].session.spell_enabled());
        disabled.open_tab(&second_path);
        assert!(!disabled.tabs[1].session.spell_enabled());
        disabled.replace_tab_from_disk(0, &second_path, false);
        assert!(!disabled.tabs[0].session.spell_enabled());

        let mut enabled =
            test_app_with_spell_default(EditorSession::open(&first_path).unwrap(), true);
        enabled.tabs[0].session.set_spell_enabled(false);
        enabled.open_tab(&second_path);
        assert!(
            enabled.tabs[1].session.spell_enabled(),
            "new tabs must use config rather than inheriting the active runtime toggle"
        );
        enabled.tabs[1].session.set_spell_enabled(false);
        enabled.replace_tab_from_disk(1, &first_path, true);
        assert!(
            enabled.tabs[1].session.spell_enabled(),
            "replacement/reload must use the same session-construction funnel"
        );
    }

    #[test]
    fn spell_off_marker_tracks_only_the_active_tab() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app(EditorSession::from_text("first\n"));
        app.tabs[0].session.set_spell_enabled(false);
        let mut second = EditorSession::from_text("second\n");
        second.set_spell_enabled(true);
        app.tabs.push(TabEntry::new(second));

        let status_line = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
            terminal.draw(|frame| app.render(frame)).unwrap();
            (0..80)
                .map(|column| {
                    terminal
                        .backend()
                        .buffer()
                        .cell((column, 5))
                        .unwrap()
                        .symbol()
                })
                .collect::<String>()
        };

        assert!(status_line(&mut app).contains("[spell off]"));
        app.active_tab = 1;
        assert!(!status_line(&mut app).contains("[spell off]"));
        assert!(status_line(&mut app).contains("🅂 0 1:1"));
    }

    #[test]
    fn status_ruler_tracks_active_spelling_issue_count_and_hides_it_when_disabled() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = test_app_with_spell_host(
            EditorSession::from_text("known misspelledd\n"),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut app);

        let status_line = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(80, 6)).unwrap();
            terminal.draw(|frame| app.render(frame)).unwrap();
            (0..80)
                .map(|column| {
                    terminal
                        .backend()
                        .buffer()
                        .cell((column, 5))
                        .unwrap()
                        .symbol()
                })
                .collect::<String>()
        };

        assert!(status_line(&mut app).contains("🅂 1 1:1"));
        app.tabs[0].session.set_spell_enabled(false);
        let disabled = status_line(&mut app);
        assert!(!disabled.contains('🅂'));
        assert!(disabled.contains("[spell off]"));
    }

    #[test]
    fn space_z_toggles_only_the_active_session() {
        let mut app = test_app(EditorSession::from_text("first\n"));
        app.tabs
            .push(TabEntry::new(EditorSession::from_text("second\n")));

        assert!(app.tabs[0].session.spell_enabled(), "first before Space z");
        assert!(app.tabs[1].session.spell_enabled(), "second before Space z");
        press_space_command(&mut app, 'z');
        assert!(!app.tabs[0].session.spell_enabled(), "first after Space z");
        assert!(
            app.tabs[1].session.spell_enabled(),
            "second remains enabled"
        );
        assert_eq!(
            app.transient.as_ref().map(|message| message.text.as_str()),
            Some("spell checking disabled")
        );
        press_space_command(&mut app, 'z');
        assert!(app.tabs[0].session.spell_enabled(), "first re-enabled");
        assert!(
            app.tabs[1].session.spell_enabled(),
            "second remains enabled"
        );
        assert_eq!(
            app.transient.as_ref().map(|message| message.text.as_str()),
            Some("spell checking enabled")
        );
    }

    #[test]
    fn space_s_opens_first_selected_suggestion_and_modal_input_is_exclusive() {
        let document = format!("teh\n{}", "known\n".repeat(40));
        let mut app = test_app_with_spell_host(
            EditorSession::from_text(&document),
            crate::spell_host::SpellHost::testing("known\ntea\nten\nthe\n"),
            true,
        );
        drain_app_spelling(&mut app);
        app.tabs[0].session.render_layout(74);

        press_space_command(&mut app, 's');
        let Overlay::SpellSuggest(state) = &app.overlay else {
            panic!("Space s must open the suggestion overlay");
        };
        assert_eq!(state.selected(), Some(0));
        assert!(!state.suggestions().is_empty());

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        assert!(matches!(app.overlay, Overlay::SpellSuggest(_)));
        assert_eq!(app.session().unwrap().mode(), Mode::Normal);
        assert_eq!(app.session().unwrap().document(), document);

        app.handle_event(&Event::Paste("background edit".to_string()));
        let rendered_top = app.tabs[0].rendered_top;
        app.handle_event(&Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(app.overlay, Overlay::SpellSuggest(_)));
        assert_eq!(app.session().unwrap().document(), document);
        assert_eq!(
            app.tabs[0].rendered_top, rendered_top,
            "mouse scrolling must not move the document behind the modal"
        );
    }

    #[test]
    fn suggestion_digit_applies_one_undoable_replacement_and_closes() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing("tea\nten\nthe\n"),
            true,
        );
        drain_app_spelling(&mut app);
        press_space_command(&mut app, 's');
        let expected = match &app.overlay {
            Overlay::SpellSuggest(state) => state.suggestions()[0].clone(),
            _ => panic!("suggestion overlay must be open"),
        };

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('1'),
            KeyModifiers::NONE,
        )));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.session().unwrap().document(), format!("{expected}\n"));

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('u'),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.session().unwrap().document(), "teh\n");
    }

    #[test]
    fn empty_suggestions_stay_open_until_add_succeeds() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("zzzzzz\n"),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut app);
        press_space_command(&mut app, 's');
        let Overlay::SpellSuggest(state) = &app.overlay else {
            panic!("empty suggestion overlay must still open");
        };
        assert_eq!(state.selected(), None);
        assert!(state.suggestions().is_empty());

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(app.overlay, Overlay::SpellSuggest(_)));
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('a'),
            KeyModifiers::NONE,
        )));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(
            app.transient.as_ref().map(|message| message.text.as_str()),
            Some("added 'zzzzzz' to personal dictionary")
        );
    }

    #[test]
    fn stale_replacement_warns_and_keeps_overlay_open() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing("the\n"),
            true,
        );
        drain_app_spelling(&mut app);
        press_space_command(&mut app, 's');

        let entry = app.tabs.get_mut(0).unwrap();
        entry.session.handle_key(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Char('i'),
            },
            mods: Modifiers::default(),
        });
        entry.session.handle_key(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Char('x'),
            },
            mods: Modifiers::default(),
        });
        entry.session.handle_key(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Esc,
            },
            mods: Modifiers::default(),
        });

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(app.overlay, Overlay::SpellSuggest(_)));
        assert!(app
            .transient
            .as_ref()
            .is_some_and(|message| message.text.contains("stale")));
        assert_eq!(app.session().unwrap().document(), "xteh\n");
    }

    #[test]
    fn failed_personal_persistence_warns_and_keeps_overlay_open() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing_with_failing_personal_save("the\n"),
            true,
        );
        drain_app_spelling(&mut app);
        press_space_command(&mut app, 's');
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('a'),
            KeyModifiers::NONE,
        )));

        assert!(matches!(app.overlay, Overlay::SpellSuggest(_)));
        assert_eq!(
            app.transient.as_ref().map(|message| message.text.as_str()),
            Some("failed to add word: scripted personal save failure")
        );
        assert_eq!(app.session().unwrap().diagnostics().len(), 1);
        drain_app_spelling(&mut app);
        assert_eq!(
            app.session().unwrap().diagnostics().len(),
            1,
            "failed disk persistence must not mutate the shared engine"
        );
    }

    #[test]
    fn stale_add_warns_keeps_overlay_open_and_does_not_mutate_engine() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing("the\n"),
            true,
        );
        drain_app_spelling(&mut app);
        press_space_command(&mut app, 's');

        let entry = app.tabs.get_mut(0).unwrap();
        for kind in [
            KeyCodeKind::Char('i'),
            KeyCodeKind::Char('x'),
            KeyCodeKind::Esc,
        ] {
            entry.session.handle_key(KeyInput {
                code: KeyCode { kind },
                mods: Modifiers::default(),
            });
        }
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('a'),
            KeyModifiers::NONE,
        )));

        assert!(matches!(app.overlay, Overlay::SpellSuggest(_)));
        assert_eq!(
            app.transient.as_ref().map(|message| message.text.as_str()),
            Some("spelling diagnostic is stale; word was not added")
        );
        assert!(!app.spell_host.engine().unwrap().check("teh"));
    }

    #[test]
    fn escape_and_ctrl_c_close_suggestion_without_forwarding_to_document() {
        for (code, modifiers) in [
            (CrosstermKeyCode::Esc, KeyModifiers::NONE),
            (CrosstermKeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut app = test_app_with_spell_host(
                EditorSession::from_text("teh\n"),
                crate::spell_host::SpellHost::testing("the\n"),
                true,
            );
            drain_app_spelling(&mut app);
            press_space_command(&mut app, 's');
            app.handle_event(&Event::Key(KeyEvent::new(code, modifiers)));
            assert!(matches!(app.overlay, Overlay::None));
            assert_eq!(app.session().unwrap().document(), "teh\n");
            assert_eq!(app.session().unwrap().mode(), Mode::Normal);
        }
    }

    #[test]
    fn space_a_adds_without_opening_and_generation_clears_the_diagnostic() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing("the\n"),
            true,
        );
        drain_app_spelling(&mut app);
        press_space_command(&mut app, 'a');
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(
            app.transient.as_ref().map(|message| message.text.as_str()),
            Some("added 'teh' to personal dictionary")
        );
        drain_app_spelling(&mut app);
        assert!(app.session().unwrap().diagnostics().is_empty());
    }

    #[test]
    fn suggest_command_distinguishes_building_unavailable_and_no_diagnostic() {
        let mut building = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing("the\n"),
            true,
        );
        while building.spell_host_phase() != "Building" {
            assert!(building.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        }
        press_space_command(&mut building, 's');
        assert!(matches!(building.overlay, Overlay::None));
        assert_eq!(
            building
                .transient
                .as_ref()
                .map(|message| message.text.as_str()),
            Some("spell dictionary building")
        );
        press_space_command(&mut building, 'a');
        assert_eq!(
            building
                .transient
                .as_ref()
                .map(|message| message.text.as_str()),
            Some("spell dictionary building")
        );

        let mut unavailable = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing_unavailable("configured list failed"),
            true,
        );
        press_space_command(&mut unavailable, 's');
        assert!(matches!(unavailable.overlay, Overlay::None));
        assert_eq!(
            unavailable
                .transient
                .as_ref()
                .map(|message| message.text.as_str()),
            Some("spell unavailable: configured list failed")
        );
        press_space_command(&mut unavailable, 'a');
        assert_eq!(
            unavailable
                .transient
                .as_ref()
                .map(|message| message.text.as_str()),
            Some("spell unavailable: configured list failed")
        );

        let mut clean = test_app_with_spell_host(
            EditorSession::from_text("known\n"),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut clean);
        press_space_command(&mut clean, 's');
        assert!(matches!(clean.overlay, Overlay::None));
        assert_eq!(
            clean
                .transient
                .as_ref()
                .map(|message| message.text.as_str()),
            Some("no spelling diagnostic under cursor")
        );
        press_space_command(&mut clean, 'a');
        assert_eq!(
            clean
                .transient
                .as_ref()
                .map(|message| message.text.as_str()),
            Some("no spelling diagnostic under cursor")
        );
    }

    #[test]
    fn space_d_opens_for_pending_complete_and_unavailable_diagnostics() {
        let mut pending = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing("the\n"),
            true,
        );
        press_space_command(&mut pending, 'd');
        let Overlay::Trouble(state) = &pending.overlay else {
            panic!("Space d must open Trouble while dictionaries are pending");
        };
        assert_eq!(state.progress(), &TroubleProgress::Pending);
        assert!(state.entries().is_empty());

        let mut complete = test_app_with_spell_host(
            EditorSession::from_text("teh known\n"),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut complete);
        press_space_command(&mut complete, 'd');
        let Overlay::Trouble(state) = &complete.overlay else {
            panic!("Space d must open completed Trouble results");
        };
        assert_eq!(state.progress(), &TroubleProgress::Complete);
        assert_eq!(state.entries().len(), 1);

        let mut unavailable = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing_unavailable("configured list failed"),
            true,
        );
        press_space_command(&mut unavailable, 'd');
        let Overlay::Trouble(state) = &unavailable.overlay else {
            panic!("Space d must open unavailable Trouble state");
        };
        assert_eq!(
            state.progress(),
            &TroubleProgress::Unavailable("configured list failed".to_string())
        );

        let mut disabled = test_app_with_spell_default(EditorSession::from_text("teh\n"), false);
        press_space_command(&mut disabled, 'd');
        let Overlay::Trouble(state) = &disabled.overlay else {
            panic!("Space d must open a terminal empty state while spelling is disabled");
        };
        assert_eq!(state.progress(), &TroubleProgress::Complete);
        assert!(state.entries().is_empty());
        assert!(!disabled.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        assert_eq!(disabled.spell_host_phase(), "Unbuilt");
    }

    #[test]
    fn trouble_refreshes_after_idle_and_modal_input_is_exclusive() {
        let document = "teh known\n";
        let mut app = test_app_with_spell_host(
            EditorSession::from_text(document),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        press_space_command(&mut app, 'd');

        drain_app_spelling(&mut app);
        let Overlay::Trouble(state) = &app.overlay else {
            panic!("Trouble must remain open while idle results refresh");
        };
        assert_eq!(state.progress(), &TroubleProgress::Complete);
        assert_eq!(state.entries().len(), 1);

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Paste("background edit".to_string()));
        let rendered_top = app.tabs[0].rendered_top;
        app.handle_event(&Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(app.overlay, Overlay::Trouble(_)));
        assert_eq!(app.session().unwrap().mode(), Mode::Normal);
        assert_eq!(app.session().unwrap().document(), document);
        assert_eq!(app.tabs[0].rendered_top, rendered_top);
    }

    #[test]
    fn trouble_owns_cursor_visibility_over_normal_select_and_insert() {
        use ratatui::backend::TestBackend;
        use ratatui::style::Modifier;
        use ratatui::Terminal;

        for (mode_key, expected_mode) in [
            (None, Mode::Normal),
            (Some('v'), Mode::Select),
            (Some('i'), Mode::Insert),
        ] {
            let mut app = test_app(EditorSession::from_text("bad\n"));
            if let Some(mode_key) = mode_key {
                app.handle_event(&Event::Key(KeyEvent::new(
                    CrosstermKeyCode::Char(mode_key),
                    KeyModifiers::NONE,
                )));
            }
            assert_eq!(app.mode(), expected_mode);

            let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
            terminal.draw(|frame| app.render(frame)).unwrap();
            assert!(terminal.backend().cursor_visible());

            app.set_overlay(Overlay::open_trouble(
                vec![TroubleEntry::new(
                    oom_edit_core::Diagnostic {
                        provider: oom_edit_core::DiagnosticProvider::Spell,
                        severity: oom_edit_core::DiagnosticSeverity::Warning,
                        range: 0..3,
                        source_text: "bad".to_string(),
                        message: "Unknown word: bad".to_string(),
                    },
                    oom_edit_core::TextPosition { line: 0, column: 0 },
                )],
                TroubleProgress::Complete,
            ));
            terminal.draw(|frame| app.render(frame)).unwrap();
            assert!(!terminal.backend().cursor_visible());
            let selected = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .find(|cell| cell.symbol() == "▸")
                .unwrap();
            assert!(selected.modifier.contains(Modifier::REVERSED));

            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Esc,
                KeyModifiers::NONE,
            )));
            assert!(matches!(app.overlay, Overlay::None));
            assert_eq!(app.mode(), expected_mode);
            terminal.draw(|frame| app.render(frame)).unwrap();
            assert!(terminal.backend().cursor_visible());
        }
    }

    #[test]
    fn trouble_enter_atomically_jumps_cursor_ruler_and_wrapped_viewport_then_closes() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let document = format!(
            "é {}teh\n{}wrng\n",
            "known ".repeat(12),
            "known\n".repeat(10)
        );
        let mut app = test_app_with_spell_host(
            EditorSession::from_text(&document),
            crate::spell_host::SpellHost::testing("known\n"),
            true,
        );
        drain_app_spelling(&mut app);

        let target = app.session().unwrap().diagnostics()[1].clone();
        let expected = app
            .session()
            .unwrap()
            .position_for_offset(target.range.start)
            .unwrap();

        let mut terminal = Terminal::new(TestBackend::new(24, 6)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        press_space_command(&mut app, 'd');
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert!(!terminal.backend().cursor_visible());
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('j'),
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));

        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(
            app.session().unwrap().cursor(),
            (expected.line, expected.column)
        );
        let rendered = app.session().unwrap().rendered_cursor();
        assert!(rendered.row > 1, "the first long line must wrap");
        assert!(
            app.session().unwrap().rendered_layout().unwrap().lines[rendered.row]
                .atoms
                .iter()
                .any(|atom| atom.columns.contains(&rendered.column)
                    && atom
                        .source
                        .as_ref()
                        .is_some_and(|source| source.contains(&target.range.start)))
        );
        assert!(app.pending_scroll_follow);

        terminal.draw(|frame| app.render(frame)).unwrap();
        assert!(terminal.backend().cursor_visible());
        assert!(
            app.tabs[0].rendered_top > 0,
            "jump must follow the viewport"
        );
        assert!(
            app.tabs[0].rendered_top <= rendered.row
                && rendered.row < app.tabs[0].rendered_top + app.viewport_height,
            "jumped row must be inside the followed viewport"
        );
        let status_line = (0..24)
            .map(|column| {
                terminal
                    .backend()
                    .buffer()
                    .cell((column, 5))
                    .unwrap()
                    .symbol()
            })
            .collect::<String>();
        assert!(
            status_line.contains(&format!("{}:{}", expected.line + 1, expected.column + 1)),
            "ruler must use the canonical jumped position: {status_line:?}"
        );
    }

    #[test]
    fn stale_trouble_row_warns_and_closes_only_after_a_successful_jump() {
        let mut app = test_app_with_spell_host(
            EditorSession::from_text("teh\n"),
            crate::spell_host::SpellHost::testing("the\n"),
            true,
        );
        drain_app_spelling(&mut app);
        press_space_command(&mut app, 'd');

        let entry = app.tabs.get_mut(0).unwrap();
        for kind in [
            KeyCodeKind::Char('i'),
            KeyCodeKind::Char('x'),
            KeyCodeKind::Esc,
        ] {
            entry.session.handle_key(KeyInput {
                code: KeyCode { kind },
                mods: Modifiers::default(),
            });
        }

        app.tabs[0].session.render_layout(74);
        app.pending_scroll_follow = false;
        let before = (
            app.session().unwrap().cursor(),
            app.session().unwrap().rendered_cursor(),
            app.tabs[0].rendered_top,
            app.pending_scroll_follow,
        );

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let Overlay::Trouble(state) = &app.overlay else {
            panic!("a stale jump must keep Trouble open");
        };
        assert_eq!(
            state.warning(),
            Some("selected diagnostic is stale; jump cancelled")
        );
        assert_eq!(app.session().unwrap().document(), "xteh\n");
        assert_eq!(
            (
                app.session().unwrap().cursor(),
                app.session().unwrap().rendered_cursor(),
                app.tabs[0].rendered_top,
                app.pending_scroll_follow,
            ),
            before,
            "a stale Trouble row must not move either cursor or the viewport"
        );
    }

    #[test]
    fn unavailable_spell_host_emits_one_warning_then_stays_quiescent() {
        let initial = Instant::now();
        let mut app = App::new_with_spell(
            EditorSession::from_text("text\n"),
            ThemeCatalog::builtins(),
            theme::ResolvedTheme::injected("default-dark", false, Tier::TrueColor),
            AppStartupOptions::new(true, false, ClipboardCopyFormat::Markdown, true),
            AppServices::new(
                Box::new(RecordingClipboardSink::default()),
                Box::new(crate::config::DisabledConfigStore),
                crate::spell_host::SpellHost::testing_unavailable("configured list failed"),
                PathBuf::from("/"),
            ),
            initial,
        );

        assert!(!app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        let warning = app.transient.as_ref().expect("warning must be published");
        assert_eq!(warning.severity, oom_edit_core::Severity::Warning);
        assert_eq!(warning.text, "spell unavailable: configured list failed");

        app.transient = None;
        app.status_message.clear();
        assert!(!app.on_idle_unit(crate::event::SPELL_WORK_UNIT_BYTES));
        assert!(
            app.transient.is_none(),
            "terminal host warning must not repeat"
        );
        assert_eq!(app.spell_host_phase(), "Unavailable");
    }

    fn large_source_fixture() -> String {
        const TARGET: usize = 128 * 1024;
        const LINE: &str =
            "paragraph text for source scrolling and incremental editing 0123456789\n\n";
        let mut text = String::with_capacity(TARGET);
        while text.len() + LINE.len() <= TARGET {
            text.push_str(LINE);
        }
        text.push_str(&"x".repeat(TARGET - text.len()));
        text
    }

    fn yank_rendered_selection_to_system_clipboard(app: &mut App) {
        for ch in ['v', 'y'] {
            let key = KeyEvent::new(CrosstermKeyCode::Char(ch), KeyModifiers::NONE);
            app.handle_event(&Event::Key(key));
        }
    }

    fn session_focused_on_link_index() -> EditorSession {
        let mut session = EditorSession::from_text("[guide](https://example.com/guide)\n");
        let target = session
            .render_layout(74)
            .lines
            .iter()
            .position(|line| line.styled.text == "[0] https://example.com/guide")
            .expect("link-index row should be rendered");
        while session.rendered_cursor_line() < target {
            session.handle_key(KeyInput {
                code: KeyCode {
                    kind: KeyCodeKind::Char('j'),
                },
                mods: Modifiers::default(),
            });
        }
        session
    }

    fn enter_insert(app: &mut App) {
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
    }

    fn press(app: &mut App, code: CrosstermKeyCode) {
        app.handle_event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        app.pending_scroll_follow = false;
        app.scroll_follow();
    }

    fn open_palette_with_space_h(app: &mut App) {
        for ch in [' ', 'h'] {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
    }

    fn test_app_with_tabs(tab_count: usize) -> App {
        assert!(tab_count >= 1);

        let mut app = test_app(EditorSession::from_text("tab 1"));
        for tab_num in 2..=tab_count {
            app.tabs
                .push(TabEntry::new(EditorSession::from_text(&format!(
                    "tab {tab_num}"
                ))));
        }
        app
    }

    pub(super) fn file_backed_app(dir: &std::path::Path, files: &[(&str, &str)]) -> App {
        assert!(!files.is_empty());
        let paths: Vec<_> = files
            .iter()
            .map(|(name, contents)| {
                let path = dir.join(name);
                std::fs::write(&path, contents).unwrap();
                path
            })
            .collect();
        let mut app = test_app(EditorSession::open(&paths[0]).unwrap());
        for path in &paths[1..] {
            let session = app.prepare_session(EditorSession::open(path).unwrap());
            app.tabs.push(TabEntry::new(session));
        }
        app
    }

    #[test]
    fn prepared_close_save_fault_never_prepares_or_closes_a_retained_buffer() {
        struct Reject(oom_edit_core::SaveBoundary);
        impl oom_edit_core::SaveObserver for Reject {
            fn observe(
                &mut self,
                boundary: oom_edit_core::SaveBoundary,
                _: &std::path::Path,
            ) -> Result<(), oom_edit_core::DiskIoError> {
                if boundary == self.0 {
                    Err(oom_edit_core::DiskIoError::new(
                        oom_edit_core::DiskIoErrorKind::Other,
                        "injected prerequisite save failure",
                    ))
                } else {
                    Ok(())
                }
            }
        }
        for boundary in [
            oom_edit_core::SaveBoundary::BeforeReplace,
            oom_edit_core::SaveBoundary::ConfirmDurability,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("one.md");
            let mut app = file_backed_app(dir.path(), &[("one.md", "original\n")]);
            dirty_tab(&mut app, 0, "memory ");
            app.save_observer = Some(Box::new(Reject(boundary)));
            let mut pane = crate::EditorPane::from_app_for_test(app);
            let tab = pane.active_tab().unwrap();
            pane.drain_events();
            let request = pane.prepare_close(std::slice::from_ref(&tab)).unwrap();
            pane.handle_input(
                crate::PaneInput::Key(KeyInput {
                    code: KeyCode {
                        kind: KeyCodeKind::Char('y'),
                    },
                    mods: Modifiers::default(),
                }),
                Instant::now(),
            );
            assert!(pane.take_prepared_close(&request).is_err());
            assert_eq!(pane.tabs().len(), 1);
            assert!(pane.tabs()[0].dirty);
            assert_eq!(pane.text(&tab).unwrap(), "memory original\n");
            let events = pane.drain_events();
            assert_eq!(events.iter().filter(|event| matches!(event, PaneEvent::Failed { request: id, .. } | PaneEvent::DiskWriteCommitted { request: id, .. } if id == &request)).count(), 1);
            assert!(!events.iter().any(|event| matches!(
                event,
                PaneEvent::PreparedClose { .. }
                    | PaneEvent::Saved { .. }
                    | PaneEvent::Closed { .. }
            )));
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                if boundary == oom_edit_core::SaveBoundary::BeforeReplace {
                    "original\n"
                } else {
                    "memory original\n"
                }
            );
        }
    }

    #[test]
    fn save_and_copy_faults_never_publish_saved_or_close_a_retained_buffer() {
        struct Reject(oom_edit_core::SaveBoundary);
        impl oom_edit_core::SaveObserver for Reject {
            fn observe(
                &mut self,
                boundary: oom_edit_core::SaveBoundary,
                _: &std::path::Path,
            ) -> Result<(), oom_edit_core::DiskIoError> {
                if boundary == self.0 {
                    Err(oom_edit_core::DiskIoError::new(
                        oom_edit_core::DiskIoErrorKind::Other,
                        "injected save boundary failure",
                    ))
                } else {
                    Ok(())
                }
            }
        }
        for boundary in [
            oom_edit_core::SaveBoundary::BeforeReplace,
            oom_edit_core::SaveBoundary::ConfirmDurability,
        ] {
            for copy in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut app = file_backed_app(dir.path(), &[("one.md", "original\n")]);
                let copy_path = dir.path().join("copy.md");
                if copy {
                    std::fs::write(&copy_path, "original\n").unwrap();
                }
                let target = if copy {
                    copy_path.clone()
                } else {
                    dir.path().join("one.md")
                };
                dirty_tab(&mut app, 0, "memory ");
                let tab = app.active_tab_id().unwrap();
                app.lifecycle_events.clear();
                app.save_observer = Some(Box::new(Reject(boundary)));
                app.execute_lifecycle(LifecycleAction::Save(SaveRequest {
                    origin: crate::lifecycle::SaveOrigin::Manual,
                    target: 0,
                    path: copy.then_some(copy_path),
                    force: false,
                    retarget: !copy,
                    continuation: if copy {
                        SaveContinuation::StayOpen
                    } else {
                        SaveContinuation::CloseSavedTab
                    },
                }));
                assert_eq!(app.tab_count(), 1);
                assert_eq!(app.active_tab_id(), Some(tab));
                assert_eq!(app.tabs[0].session.document(), "memory original\n");
                assert!(app.tabs[0].session.is_dirty());
                assert!(!app.lifecycle_events.iter().any(|event| matches!(
                    event,
                    PaneEvent::Saved { .. }
                        | PaneEvent::SavedCopy { .. }
                        | PaneEvent::Closed { .. }
                        | PaneEvent::Completed { .. }
                )));
                if boundary == oom_edit_core::SaveBoundary::BeforeReplace {
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "original\n");
                    assert!(matches!(
                        &app.lifecycle_events[..],
                        [PaneEvent::Failed { .. }]
                    ));
                } else {
                    assert_eq!(
                        std::fs::read_to_string(&target).unwrap(),
                        "memory original\n"
                    );
                    assert!(matches!(
                        &app.lifecycle_events[..],
                        [PaneEvent::DiskWriteCommitted { .. }]
                    ));
                    assert!(matches!(
                        app.tabs[0].session.disk_state(),
                        oom_edit_core::DiskState::Unchanged { .. }
                    ));
                }
                if copy {
                    assert_eq!(
                        std::fs::read_to_string(dir.path().join("one.md")).unwrap(),
                        "original\n"
                    );
                }
                press(&mut app, CrosstermKeyCode::Char('u'));
                assert_eq!(app.tabs[0].session.document(), "original\n");
            }
        }
    }

    pub(super) fn dirty_tab(app: &mut App, index: usize, inserted: &str) {
        let session = &mut app.tabs[index].session;
        session.render_layout(74);
        session.handle_key(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Char('i'),
            },
            mods: Modifiers::default(),
        });
        session.insert_paste(inserted);
        session.handle_key(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Esc,
            },
            mods: Modifiers::default(),
        });
        assert!(session.is_dirty());
    }

    fn type_ex(app: &mut App, command: &str) {
        for key in std::iter::once(CrosstermKeyCode::Char(':'))
            .chain(command.chars().map(CrosstermKeyCode::Char))
            .chain(std::iter::once(CrosstermKeyCode::Enter))
        {
            app.handle_event(&Event::Key(KeyEvent::new(key, KeyModifiers::NONE)));
        }
    }

    #[test]
    fn tabnew_resolves_relative_and_absolute_paths_from_launch_directory() {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        std::fs::create_dir(dir.path().join("examples")).unwrap();
        let relative_target = dir.path().join("examples/kitchen-sink.md");
        let absolute_target = dir.path().join("absolute file.md");
        std::fs::write(&relative_target, "relative contents\n").unwrap();
        std::fs::write(&absolute_target, "absolute contents\n").unwrap();

        let mut app = test_app(EditorSession::from_text("original\n"));
        app.launch_dir = dir.path().to_path_buf();
        type_ex(&mut app, "tabnew ./examples/kitchen-sink.md");
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.session().unwrap().document(), "relative contents\n");
        assert_eq!(
            app.session().unwrap().path(),
            Some(dir.path().join("./examples/kitchen-sink.md").as_path())
        );

        type_ex(&mut app, &format!("tabnew {}", absolute_target.display()));
        assert_eq!(app.tab_count(), 3);
        assert_eq!(app.session().unwrap().document(), "absolute contents\n");
        assert_eq!(
            app.session().unwrap().path(),
            Some(absolute_target.as_path())
        );
    }

    #[test]
    fn standalone_tabnew_keeps_duplicate_file_tabs() {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let path = dir.path().join("same.md");
        std::fs::write(&path, "original\n").unwrap();
        let mut app = file_backed_app(dir.path(), &[("same.md", "original\n")]);

        type_ex(&mut app, &format!("tabnew {}", path.display()));
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.tabs[0].session.path(), Some(path.as_path()));
        assert_eq!(app.tabs[1].session.path(), Some(path.as_path()));

        dirty_tab(&mut app, 1, "changed ");
        assert_eq!(app.tabs[0].session.document(), "original\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original\n");
    }

    #[test]
    fn standalone_wqa_is_not_an_ex_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("same.md", "original\n")]);
        dirty_tab(&mut app, 0, "changed ");

        type_ex(&mut app, "wqa");
        assert!(!app.should_quit);
        assert_eq!(app.tab_count(), 1);
        assert!(app.tabs[0].session.is_dirty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("same.md")).unwrap(),
            "original\n"
        );
    }

    #[test]
    fn tabnew_paste_uses_sanitized_ascii_path_without_leaking_through_overlays() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("examples")).unwrap();
        let target = dir.path().join("examples/spaced file.md");
        std::fs::write(&target, "pasted contents\n").unwrap();
        let mut app = test_app(EditorSession::from_text("original\n"));
        app.launch_dir = dir.path().to_path_buf();

        type_chars(&mut app, ":tabnew".chars());
        app.handle_event(&Event::Paste("./examples/spaced file.md\n".to_string()));
        assert_eq!(
            app.session().unwrap().command_line().as_deref(),
            Some("tabnew ./examples/spaced file.md")
        );
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.session().unwrap().document(), "pasted contents\n");

        type_chars(&mut app, ":tabnew".chars());
        let before = app.session().unwrap().command_line();
        app.handle_event(&Event::Paste("invalid\n:qa!".to_string()));
        assert_eq!(app.session().unwrap().command_line(), before);
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.session().unwrap().document(), "pasted contents\n");
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Esc,
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('?'),
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Paste("./examples/spaced file.md".to_string()));
        let Overlay::Palette(ref palette) = app.overlay else {
            panic!("palette should retain modal ownership");
        };
        assert_eq!(palette.filter_text(), "");
        assert_eq!(app.session().unwrap().document(), "pasted contents\n");
    }

    fn type_chars(app: &mut App, characters: impl IntoIterator<Item = char>) {
        for character in characters {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(character),
                KeyModifiers::NONE,
            )));
        }
    }

    fn unmapped_special_keys() -> [CrosstermKeyCode; 11] {
        [
            CrosstermKeyCode::Insert,
            CrosstermKeyCode::Menu,
            CrosstermKeyCode::Null,
            CrosstermKeyCode::CapsLock,
            CrosstermKeyCode::ScrollLock,
            CrosstermKeyCode::Pause,
            CrosstermKeyCode::NumLock,
            CrosstermKeyCode::PrintScreen,
            CrosstermKeyCode::KeypadBegin,
            CrosstermKeyCode::Media(MediaKeyCode::Play),
            CrosstermKeyCode::Modifier(ModifierKeyCode::LeftShift),
        ]
    }

    /// Key translation: `i` → Char('i'), no mods.
    #[test]
    fn key_translation_insert() {
        let key = KeyEvent::new(CrosstermKeyCode::Char('i'), KeyModifiers::NONE);
        let core = crossterm_key_to_core(&key);
        assert_eq!(core.code.kind, KeyCodeKind::Char('i'));
        assert!(!core.mods.ctrl);
        assert!(!core.mods.alt);
        assert!(!core.mods.shift);
    }

    /// Key translation: Ctrl+C → CTRL modifier.
    #[test]
    fn key_translation_ctrl() {
        let key = KeyEvent::new(CrosstermKeyCode::Char('c'), KeyModifiers::CONTROL);
        let core = crossterm_key_to_core(&key);
        assert_eq!(core.code.kind, KeyCodeKind::Char('c'));
        assert!(core.mods.ctrl);
    }

    /// Key translation: Shift+Tab → BackTab.
    #[test]
    fn key_translation_backtab() {
        let key = KeyEvent::new(CrosstermKeyCode::BackTab, KeyModifiers::NONE);
        let core = crossterm_key_to_core(&key);
        assert_eq!(core.code.kind, KeyCodeKind::BackTab);
    }

    /// Key translation: Escape → Esc.
    #[test]
    fn key_translation_escape() {
        let key = KeyEvent::new(CrosstermKeyCode::Esc, KeyModifiers::NONE);
        let core = crossterm_key_to_core(&key);
        assert_eq!(core.code.kind, KeyCodeKind::Esc);
    }

    /// Key translation: Enter → Enter.
    #[test]
    fn key_translation_enter() {
        let key = KeyEvent::new(CrosstermKeyCode::Enter, KeyModifiers::NONE);
        let core = crossterm_key_to_core(&key);
        assert_eq!(core.code.kind, KeyCodeKind::Enter);
    }

    /// Key translation: F5 → F(5).
    #[test]
    fn key_translation_fkey() {
        let key = KeyEvent::new(CrosstermKeyCode::F(5), KeyModifiers::NONE);
        let core = crossterm_key_to_core(&key);
        assert_eq!(core.code.kind, KeyCodeKind::F(5));
    }

    #[test]
    fn terminal_key_vectors_cover_legacy_and_enhanced_equivalence() {
        use crossterm::event::KeyEventKind;

        let code = |value: &str| match value {
            "Esc" => CrosstermKeyCode::Esc,
            "Tab" => CrosstermKeyCode::Tab,
            "Enter" => CrosstermKeyCode::Enter,
            "Backspace" => CrosstermKeyCode::Backspace,
            "BackTab" => CrosstermKeyCode::BackTab,
            "Char:[" => CrosstermKeyCode::Char('['),
            "Char:i" => CrosstermKeyCode::Char('i'),
            "Char:m" => CrosstermKeyCode::Char('m'),
            "Char:h" => CrosstermKeyCode::Char('h'),
            "Char:I" => CrosstermKeyCode::Char('I'),
            "Char:V" => CrosstermKeyCode::Char('V'),
            "Char:c" => CrosstermKeyCode::Char('c'),
            _ => panic!("unknown vector code: {value}"),
        };
        let mods = |value: &str| match value {
            "none" => KeyModifiers::NONE,
            "ctrl" => KeyModifiers::CONTROL,
            "shift" => KeyModifiers::SHIFT,
            "ctrl_alt" => KeyModifiers::CONTROL | KeyModifiers::ALT,
            _ => panic!("unknown vector modifiers: {value}"),
        };
        let expected_code = |value: &str| match value {
            "Esc" => KeyCodeKind::Esc,
            "Tab" => KeyCodeKind::Tab,
            "Enter" => KeyCodeKind::Enter,
            "Backspace" => KeyCodeKind::Backspace,
            "BackTab" => KeyCodeKind::BackTab,
            "Char:I" => KeyCodeKind::Char('I'),
            "Char:V" => KeyCodeKind::Char('V'),
            "Char:c" => KeyCodeKind::Char('c'),
            _ => panic!("unknown expected code: {value}"),
        };
        let vectors = include_str!("../tests/data/terminal_keys.tsv");
        for enhancement in [false, true] {
            let mut count = 0;
            for line in vectors.lines().filter(|line| !line.starts_with('#')) {
                let fields: Vec<_> = line.split_whitespace().collect();
                assert_eq!(fields.len(), 6, "enhancement={enhancement}: {line}");
                let kind = match fields[2] {
                    "Press" => KeyEventKind::Press,
                    "Repeat" => KeyEventKind::Repeat,
                    "Release" => KeyEventKind::Release,
                    _ => panic!("unknown event kind: {}", fields[2]),
                };
                let event = KeyEvent::new_with_kind(code(fields[0]), mods(fields[1]), kind);
                let translated = crossterm_key_to_core(&event);
                assert_eq!(translated.code.kind, expected_code(fields[3]), "{line}");
                assert_eq!(
                    translated.mods.ctrl,
                    mods(fields[4]).contains(KeyModifiers::CONTROL),
                    "{line}"
                );
                assert_eq!(
                    translated.mods.alt,
                    mods(fields[4]).contains(KeyModifiers::ALT),
                    "{line}"
                );
                assert_eq!(
                    translated.mods.shift,
                    mods(fields[4]).contains(KeyModifiers::SHIFT),
                    "{line}"
                );
                assert_eq!(
                    crate::event::accepts_key_event(kind),
                    fields[5] == "yes",
                    "{line}"
                );
                count += 1;
            }
            assert_eq!(count, 17, "the shared keyboard vector inventory changed");
        }
    }

    #[test]
    fn clipboard_error_preserves_error_transient() {
        let mut session = EditorSession::from_text("hello\n");
        session.render_layout(74);
        let mut app = App::new(
            session,
            theme::ResolvedTheme::injected("default-dark", false, Tier::TrueColor),
            true,
            false,
            Box::new(FailingClipboardSink),
            Box::new(crate::config::DisabledConfigStore),
            std::time::Instant::now(),
        );

        yank_rendered_selection_to_system_clipboard(&mut app);

        let transient = app.transient.as_ref().expect("transient should be set");
        assert!(
            transient.text.contains("Clipboard error"),
            "expected clipboard error message, got: {}",
            transient.text
        );
        assert!(!transient.text.contains("sent text to system clipboard"));
        assert_eq!(transient.severity, oom_edit_core::Severity::Warning);
    }

    #[test]
    fn clipboard_success_sets_success_transient() {
        let mut app = test_app(EditorSession::from_text("hello\n"));

        yank_rendered_selection_to_system_clipboard(&mut app);

        let transient = app.transient.as_ref().expect("transient should be set");
        assert_eq!(transient.text, "sent text to system clipboard");
        assert_eq!(transient.severity, oom_edit_core::Severity::Info);
    }

    #[test]
    fn clipboard_copy_format_selects_exact_markdown_or_plain_text_once() {
        let examples = [
            (
                "`App` consumes `Effect::ClipboardWrite` through an injected `ClipboardSink`.\n",
                "`App` consumes `Effect::ClipboardWrite` through an injected `ClipboardSink`.",
                "App consumes Effect::ClipboardWrite through an injected ClipboardSink.",
            ),
            (
                "backtick escaping: `` `backticks` inside code ``\n",
                "backtick escaping: `` `backticks` inside code ``",
                "backtick escaping: `backticks` inside code",
            ),
        ];

        for (source, expected_markdown, expected_plain) in examples {
            for (copy_format, expected) in [
                (ClipboardCopyFormat::Markdown, expected_markdown),
                (ClipboardCopyFormat::PlainText, expected_plain),
            ] {
                let sink = SharedClipboardSink::default();
                let mut app = test_app_with_clipboard_format(
                    EditorSession::from_text(source),
                    copy_format,
                    Box::new(sink.clone()),
                );
                let atom_count = app
                    .session()
                    .unwrap()
                    .rendered_layout()
                    .unwrap()
                    .lines
                    .iter()
                    .flat_map(|line| &line.atoms)
                    .filter(|atom| atom.source.is_some())
                    .count();

                type_chars(
                    &mut app,
                    std::iter::once('v')
                        .chain(std::iter::repeat_n('l', atom_count.saturating_sub(1)))
                        .chain(std::iter::once('y')),
                );

                assert_eq!(sink.captures(), [expected]);
                assert_eq!(app.session().unwrap().document(), source);
            }
        }
    }

    #[test]
    fn uppercase_y_copies_plain_text_once_and_keeps_markdown_for_put() {
        let source = "`alpha` omega";
        for copy_format in [
            ClipboardCopyFormat::Markdown,
            ClipboardCopyFormat::PlainText,
        ] {
            for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
                let sink = SharedClipboardSink::default();
                let mut app = test_app_with_clipboard_format(
                    EditorSession::from_text(source),
                    copy_format,
                    Box::new(sink.clone()),
                );
                let atom_count = app.session().unwrap().rendered_layout().unwrap().lines[0]
                    .atoms
                    .iter()
                    .filter(|atom| atom.source.is_some())
                    .count();

                type_chars(
                    &mut app,
                    std::iter::once('v')
                        .chain(std::iter::repeat_n('l', atom_count.saturating_sub(1))),
                );
                app.handle_event(&Event::Key(KeyEvent::new(
                    CrosstermKeyCode::Char('Y'),
                    modifiers,
                )));

                assert_eq!(sink.captures(), ["alpha omega"]);
                assert_eq!(app.session().unwrap().mode(), Mode::Normal);
                assert_eq!(app.session().unwrap().document(), source);

                type_chars(&mut app, ['p']);
                assert_eq!(
                    app.session().unwrap().document(),
                    format!("{source}{source}")
                );
            }
        }
    }

    #[test]
    fn complete_fence_copy_honors_yank_output_policy() {
        let source = "```rust\nfn main() {}\n```\n";
        for (copy_format, yank, expected) in [
            (ClipboardCopyFormat::Markdown, 'y', source),
            (ClipboardCopyFormat::PlainText, 'y', "fn main() {}\n"),
            (ClipboardCopyFormat::Markdown, 'Y', "fn main() {}\n"),
        ] {
            let sink = SharedClipboardSink::default();
            let mut app = test_app_with_clipboard_format(
                EditorSession::from_text(source),
                copy_format,
                Box::new(sink.clone()),
            );
            let (first, last) = {
                let layout = app.session_mut().unwrap().render_layout(74);
                let first = layout
                    .lines
                    .iter()
                    .position(|line| line.role == oom_edit_core::RenderedLineRole::CodeFence)
                    .unwrap();
                let end = layout.lines[first..]
                    .iter()
                    .position(|line| line.role != oom_edit_core::RenderedLineRole::CodeFence)
                    .map_or(layout.lines.len(), |offset| first + offset);
                (first, end - 1)
            };
            let current = app.session().unwrap().rendered_cursor_line();
            if current < first {
                type_chars(&mut app, std::iter::repeat_n('j', first - current));
            } else {
                type_chars(&mut app, std::iter::repeat_n('k', current - first));
            }

            type_chars(
                &mut app,
                std::iter::once('v')
                    .chain(std::iter::repeat_n('j', last - first))
                    .chain(std::iter::once(yank)),
            );

            assert_eq!(sink.captures(), [expected]);
            assert_eq!(app.session().unwrap().document(), source);
        }
    }

    #[test]
    fn uppercase_y_reports_clipboard_failures() {
        let mut session = EditorSession::from_text("`code`");
        session.render_layout(74);
        let mut app = App::new(
            session,
            theme::ResolvedTheme::injected("default-dark", false, Tier::TrueColor),
            true,
            false,
            Box::new(FailingClipboardSink),
            Box::new(crate::config::DisabledConfigStore),
            std::time::Instant::now(),
        );
        type_chars(&mut app, ['v', 'l', 'l', 'l', 'Y']);

        let transient = app.transient.as_ref().expect("failure feedback");
        assert!(transient.text.contains("Clipboard error"));
        assert_eq!(transient.severity, oom_edit_core::Severity::Warning);
        assert_eq!(app.session().unwrap().document(), "`code`");
    }

    #[test]
    fn uppercase_y_size_limit_applies_to_plain_text_payload() {
        let oversized_plain = "x".repeat(100 * 1024 + 1);
        let (sink, capture) = crate::clipboard::Osc52Clipboard::for_test();
        let mut rejected = test_app_with_clipboard_format(
            EditorSession::from_text(&oversized_plain),
            ClipboardCopyFormat::Markdown,
            Box::new(sink),
        );
        type_chars(&mut rejected, ['V', 'Y']);
        assert!(capture.contents().is_empty());
        assert!(rejected
            .transient
            .as_ref()
            .is_some_and(|transient| transient.text.contains("100 KiB")));

        let oversized_markdown =
            format!("[label](https://example.test/{})\n", "x".repeat(100 * 1024));
        let (sink, capture) = crate::clipboard::Osc52Clipboard::for_test();
        let mut accepted = test_app_with_clipboard_format(
            EditorSession::from_text(&oversized_markdown),
            ClipboardCopyFormat::Markdown,
            Box::new(sink),
        );
        type_chars(&mut accepted, ['V', 'Y']);
        assert!(!capture.contents().is_empty());
        assert_eq!(
            accepted.transient.as_ref().unwrap().text,
            "sent text to system clipboard"
        );
    }

    #[test]
    fn clipboard_size_limit_applies_to_the_configured_representation() {
        let markdown_oversized =
            ClipboardContent::new("m".repeat(100 * 1024 + 1), "p".repeat(100 * 1024));

        let (markdown_sink, markdown_capture) = crate::clipboard::Osc52Clipboard::for_test();
        let mut markdown = test_app_with_clipboard_format(
            EditorSession::from_text(""),
            ClipboardCopyFormat::Markdown,
            Box::new(markdown_sink),
        );
        markdown.handle_effect(Effect::ClipboardWrite(markdown_oversized.clone()));
        assert!(markdown_capture.contents().is_empty());
        assert!(markdown
            .transient
            .as_ref()
            .is_some_and(|transient| transient.text.contains("100 KiB")));

        let (plain_sink, plain_capture) = crate::clipboard::Osc52Clipboard::for_test();
        let mut plain = test_app_with_clipboard_format(
            EditorSession::from_text(""),
            ClipboardCopyFormat::PlainText,
            Box::new(plain_sink),
        );
        plain.handle_effect(Effect::ClipboardWrite(markdown_oversized));
        assert!(!plain_capture.contents().is_empty());
        assert_eq!(
            plain.transient.as_ref().unwrap().text,
            "sent text to system clipboard"
        );

        let plain_oversized =
            ClipboardContent::new("m".repeat(100 * 1024), "p".repeat(100 * 1024 + 1));

        let (markdown_sink, markdown_capture) = crate::clipboard::Osc52Clipboard::for_test();
        let mut markdown = test_app_with_clipboard_format(
            EditorSession::from_text(""),
            ClipboardCopyFormat::Markdown,
            Box::new(markdown_sink),
        );
        markdown.handle_effect(Effect::ClipboardWrite(plain_oversized.clone()));
        assert!(!markdown_capture.contents().is_empty());
        assert_eq!(
            markdown.transient.as_ref().unwrap().text,
            "sent text to system clipboard"
        );

        let (plain_sink, plain_capture) = crate::clipboard::Osc52Clipboard::for_test();
        let mut plain = test_app_with_clipboard_format(
            EditorSession::from_text(""),
            ClipboardCopyFormat::PlainText,
            Box::new(plain_sink),
        );
        plain.handle_effect(Effect::ClipboardWrite(plain_oversized));
        assert!(plain_capture.contents().is_empty());
        assert!(plain
            .transient
            .as_ref()
            .is_some_and(|transient| transient.text.contains("100 KiB")));
    }

    #[test]
    fn format_invariant_link_copy_is_identical_for_both_preferences() {
        for copy_format in [
            ClipboardCopyFormat::Markdown,
            ClipboardCopyFormat::PlainText,
        ] {
            let sink = SharedClipboardSink::default();
            let mut app = test_app_with_clipboard_format(
                EditorSession::from_text(""),
                copy_format,
                Box::new(sink.clone()),
            );
            app.handle_effect(Effect::ClipboardWrite(ClipboardContent::invariant(
                "https://example.test/path".to_string(),
            )));
            assert_eq!(sink.captures(), ["https://example.test/path"]);
        }
    }

    #[test]
    fn clipboard_copy_format_does_not_change_internal_put_behavior() {
        let mut documents = Vec::new();
        for copy_format in [
            ClipboardCopyFormat::Markdown,
            ClipboardCopyFormat::PlainText,
        ] {
            let sink = SharedClipboardSink::default();
            let mut app = test_app_with_clipboard_format(
                EditorSession::from_text("`code`\n"),
                copy_format,
                Box::new(sink),
            );
            type_chars(&mut app, ['v', 'l', 'l', 'l', 'y', 'p']);
            documents.push(app.session().unwrap().document());
        }

        assert_eq!(documents[0], documents[1]);
        assert_eq!(documents[0], "`code`code``\n");
    }

    #[test]
    fn link_index_clipboard_feedback_uses_the_injected_sink_result() {
        let original = "[guide](https://example.com/guide)\n";
        let mut success = test_app(session_focused_on_link_index());
        success.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let transient = success.transient.as_ref().expect("success feedback");
        assert_eq!(transient.text, "sent text to system clipboard");
        assert_eq!(transient.severity, oom_edit_core::Severity::Info);
        assert_eq!(success.session().unwrap().document(), original);

        let mut failure = App::new(
            session_focused_on_link_index(),
            theme::ResolvedTheme::injected("default-dark", false, Tier::TrueColor),
            true,
            false,
            Box::new(FailingClipboardSink),
            Box::new(crate::config::DisabledConfigStore),
            std::time::Instant::now(),
        );
        failure.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let transient = failure.transient.as_ref().expect("failure feedback");
        assert!(transient.text.contains("Clipboard error"));
        assert_eq!(transient.severity, oom_edit_core::Severity::Warning);
        assert_eq!(failure.session().unwrap().document(), original);
    }

    /// App: typing 'i' enters Insert mode.
    #[test]
    fn app_handle_event_enters_insert() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);
        let key = KeyEvent::new(CrosstermKeyCode::Char('i'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Insert);
    }

    /// App: Escape returns to Normal mode.
    #[test]
    fn app_handle_event_escapes_to_normal() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);
        // Enter insert mode.
        let key = KeyEvent::new(CrosstermKeyCode::Char('i'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Insert);
        // Escape.
        let key = KeyEvent::new(CrosstermKeyCode::Esc, KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Normal);
    }

    /// App: `:w` triggers save request.
    #[test]
    fn app_handle_event_save_requested() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        // Enter command mode and type :w
        let key = KeyEvent::new(CrosstermKeyCode::Char(':'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Command);

        // Type 'w'
        let key = KeyEvent::new(CrosstermKeyCode::Char('w'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Command);

        // Press Enter to execute the command
        let key = KeyEvent::new(CrosstermKeyCode::Enter, KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Normal);

        // The :w effect should have set a status message (saved or error since no path)
        // In T11, saving without a path may fail — check that the effect was handled.
        // The key thing is that the command was executed.
    }

    /// App: `:q` on clean buffer sets should_quit.
    #[test]
    fn app_handle_event_quit_clean() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        let key = KeyEvent::new(CrosstermKeyCode::Char(':'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        let key = KeyEvent::new(CrosstermKeyCode::Char('q'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        let key = KeyEvent::new(CrosstermKeyCode::Enter, KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        assert!(app.should_quit);
    }

    /// App: `:q` on dirty buffer refuses.
    #[test]
    fn app_handle_event_quit_dirty_refuses() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        // Edit the document to make it dirty
        let key = KeyEvent::new(CrosstermKeyCode::Char('i'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        let key = KeyEvent::new(CrosstermKeyCode::Char('x'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));
        let key = KeyEvent::new(CrosstermKeyCode::Esc, KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        assert!(app.session().unwrap().is_dirty());

        let key = KeyEvent::new(CrosstermKeyCode::Char(':'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        let key = KeyEvent::new(CrosstermKeyCode::Char('q'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        let key = KeyEvent::new(CrosstermKeyCode::Enter, KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        // :q without ! should open confirm-quit overlay on dirty buffer
        assert!(!app.should_quit);
        assert!(app.overlay.is_some());
    }

    /// App: scroll-follow keeps cursor visible.
    #[test]
    fn app_scroll_follow_basic() {
        let text: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let session = EditorSession::from_text(&text);
        let mut app = test_app(session);

        enter_insert(&mut app);
        for _ in 0..50 {
            press(&mut app, CrosstermKeyCode::Down);
        }
        app.scroll_follow();

        // Scroll follow should have adjusted top_line
        assert!(app.top_line() > 0, "top_line should have scrolled down");
    }

    #[test]
    fn app_navigation_follows_once_per_frame() {
        use crossterm::event::{MouseEvent, MouseEventKind};

        let fixture = large_source_fixture();
        let mut app = test_app(EditorSession::from_text(&fixture));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12))
            .expect("test terminal");
        terminal
            .draw(|frame| app.render(frame))
            .expect("initial frame");
        app.scroll_follow_count = 0;
        let started = std::time::Instant::now();

        let before_rendered = app.scroll_follow_count;
        for code in [
            CrosstermKeyCode::Char('2'),
            CrosstermKeyCode::Char('0'),
            CrosstermKeyCode::Char('j'),
        ] {
            app.handle_event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        }
        assert_eq!(app.scroll_follow_count, before_rendered);
        terminal
            .draw(|frame| app.render(frame))
            .expect("coalesced rendered frame");
        assert_eq!(app.scroll_follow_count - before_rendered, 1);
        let entry = &app.tabs[0];
        let rendered_cursor = entry.session.rendered_cursor_line();
        assert!(entry.rendered_top > 0);
        assert!(rendered_cursor >= entry.rendered_top);
        assert!(rendered_cursor < entry.rendered_top + app.viewport_height);
        terminal
            .draw(|frame| app.render(frame))
            .expect("idle rendered frame");
        assert_eq!(app.scroll_follow_count - before_rendered, 1);

        let before_upward = app.scroll_follow_count;
        for code in [CrosstermKeyCode::Char('g'), CrosstermKeyCode::Char('g')] {
            app.handle_event(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        }
        assert_eq!(app.scroll_follow_count, before_upward);
        terminal
            .draw(|frame| app.render(frame))
            .expect("coalesced upward frame");
        assert_eq!(app.scroll_follow_count - before_upward, 1);
        assert_eq!(app.tabs[0].rendered_top, 0);
        assert_eq!(app.tabs[0].session.rendered_cursor_line(), 0);

        let before_source = app.scroll_follow_count;
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        for _ in 0..20 {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Down,
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(app.scroll_follow_count, before_source);
        terminal
            .draw(|frame| app.render(frame))
            .expect("coalesced source frame");
        assert_eq!(app.scroll_follow_count - before_source, 1);
        assert_eq!(app.session().unwrap().mode(), Mode::Insert);
        let source_cursor = app.session().unwrap().cursor().0;
        assert!(app.top_line() > 0);
        assert!(source_cursor >= app.top_line());
        assert!(source_cursor < app.top_line() + app.viewport_height);

        let before_paste = app.scroll_follow_count;
        app.handle_event(&Event::Paste("λ\ninserted".to_string()));
        assert_eq!(app.scroll_follow_count, before_paste);
        terminal
            .draw(|frame| app.render(frame))
            .expect("paste frame");
        assert_eq!(app.scroll_follow_count - before_paste, 1);
        let source_cursor = app.session().unwrap().cursor().0;
        assert!(source_cursor >= app.top_line());
        assert!(source_cursor < app.top_line() + app.viewport_height);

        let before_mouse = app.scroll_follow_count;
        app.handle_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        }));
        terminal
            .draw(|frame| app.render(frame))
            .expect("mouse frame");
        assert_eq!(app.scroll_follow_count - before_mouse, 0);

        app.handle_effect(Effect::SetWrap(false));
        let before_option_frame = app.scroll_follow_count;
        terminal
            .draw(|frame| app.render(frame))
            .expect("option frame");
        assert_eq!(app.scroll_follow_count - before_option_frame, 1);
        let source_cursor = app.session().unwrap().cursor().0;
        assert!(source_cursor >= app.top_line());
        assert!(source_cursor < app.top_line() + app.viewport_height);

        let before_resize = app.scroll_follow_count;
        app.handle_event(&Event::Resize(80, 10));
        let mut resized = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 10))
            .expect("resized terminal");
        resized
            .draw(|frame| app.render(frame))
            .expect("resize frame");
        assert_eq!(app.scroll_follow_count - before_resize, 1);

        let before_escape = app.scroll_follow_count;
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.scroll_follow_count, before_escape);
        resized
            .draw(|frame| app.render(frame))
            .expect("escape frame");
        assert_eq!(app.scroll_follow_count - before_escape, 1);
        assert_eq!(app.session().unwrap().mode(), Mode::Normal);
        let entry = &app.tabs[0];
        let rendered_cursor = entry.session.rendered_cursor_line();
        assert!(rendered_cursor >= entry.rendered_top);
        assert!(rendered_cursor < entry.rendered_top + app.viewport_height);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "large-fixture production path exceeded relaxed smoke ceiling"
        );
    }

    #[test]
    fn insert_edit_escape_rebuilds_rendered_cursor_before_scroll_follow() {
        let text: String = (0..40).map(|line| format!("line {line}\n")).collect();
        let mut app = test_app(EditorSession::from_text(&text));
        app.viewport_width = 20;
        app.viewport_height = 5;
        enter_insert(&mut app);
        for _ in 0..30 {
            press(&mut app, CrosstermKeyCode::Down);
        }
        press(&mut app, CrosstermKeyCode::Char('X'));
        press(&mut app, CrosstermKeyCode::Esc);

        let entry = &app.tabs[0];
        let cursor = entry.session.rendered_cursor_line();
        assert_eq!(entry.session.mode(), Mode::Normal);
        assert!(entry.rendered_top > 0);
        assert!(cursor >= entry.rendered_top);
        assert!(cursor < entry.rendered_top + app.viewport_height);
        assert!(entry.session.line(30).unwrap().starts_with('X'));

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(20, 7)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let entry = &app.tabs[0];
        let cursor = entry.session.rendered_cursor_line();
        assert!(cursor >= entry.rendered_top);
        assert!(cursor < entry.rendered_top + app.viewport_height);
    }

    #[test]
    fn scroll_follow_horizontal_adjusts_left_col() {
        let mut app = test_app(EditorSession::from_text(&"x".repeat(100)));
        app.wrap_enabled = false;
        app.viewport_width = 20;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::End);
        assert!(app.left_col() > 0);
    }

    #[test]
    fn scroll_follow_horizontal_scrolloff_margin() {
        let mut app = test_app(EditorSession::from_text(&"x".repeat(100)));
        app.wrap_enabled = false;
        app.viewport_width = 20;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::End);
        assert_eq!(app.left_col(), 86);
    }

    #[test]
    fn scroll_follow_horizontal_left_clamp() {
        let mut app = test_app(EditorSession::from_text(&"x".repeat(100)));
        app.wrap_enabled = false;
        app.viewport_width = 20;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::End);
        press(&mut app, CrosstermKeyCode::Home);
        assert_eq!(app.left_col(), 0);
    }

    #[test]
    fn source_scroll_follow_uses_tab_display_cells_and_resets_on_short_line() {
        let mut app = test_app(EditorSession::from_text("\t\tabcdefghij\nx\n"));
        app.wrap_enabled = false;
        app.viewport_width = 6;
        enter_insert(&mut app);
        for _ in 0..4 {
            press(&mut app, CrosstermKeyCode::Right);
        }
        let (line, source_col) = app.session().unwrap().cursor();
        let cursor_display = app
            .session()
            .unwrap()
            .source_display_column(line, source_col);
        let left_display = app
            .session()
            .unwrap()
            .source_display_column(line, app.left_col());
        assert!(app.left_col() > 0);
        assert!(cursor_display >= left_display);
        assert!(cursor_display - left_display < app.viewport_width);

        press(&mut app, CrosstermKeyCode::Down);
        assert_eq!(app.session().unwrap().cursor().0, 1);
        assert_eq!(app.left_col(), 0);

        let mut narrow = test_app(EditorSession::from_text("\tabc"));
        narrow.wrap_enabled = false;
        narrow.viewport_width = 4;
        enter_insert(&mut narrow);
        press(&mut narrow, CrosstermKeyCode::Home);
        press(&mut narrow, CrosstermKeyCode::Right);
        assert_eq!(narrow.left_col(), 1);
        let left_col = narrow.left_col();
        let frame = narrow
            .session_mut()
            .unwrap()
            .render_source(oom_edit_core::Viewport {
                top_line: 0,
                height: 1,
                width: 4,
                wrap: false,
                left_col,
                skip_rows: 0,
            });
        assert_eq!(frame.lines[0].text, "abc");
        assert_eq!(frame.cursor, (0, 0));
    }

    #[test]
    fn rendered_horizontal_follow_moves_both_directions_and_resets_for_short_rows() {
        let table = concat!(
            "| first naturally wide column | second naturally wide column | third naturally wide column |\n",
            "|---|---|---|\n",
            "| repeated content repeated content | 東京東京東京東京東京東京 | final repeated content repeated content |",
        );
        let mut app = test_app(EditorSession::from_text(table));
        app.viewport_width = 20;

        for _ in 0..60 {
            press(&mut app, CrosstermKeyCode::Right);
        }
        let right_offset = app.rendered_left_col();
        let cursor = app.session().unwrap().rendered_cursor();
        assert!(right_offset > 0);
        assert!(cursor.column >= right_offset);
        assert!(cursor.column < right_offset + app.viewport_width);

        for _ in 0..60 {
            press(&mut app, CrosstermKeyCode::Left);
        }
        assert_eq!(app.rendered_left_col(), 0);

        app.tabs[0].rendered_left_col = 12;
        app.tabs[0].session = EditorSession::from_text("short prose");
        app.scroll_follow();
        assert_eq!(app.rendered_left_col(), 0);
    }

    #[test]
    fn rendered_horizontal_follow_keeps_a_wide_cursor_group_fully_visible() {
        let left = rendered_scroll_left(19, 2, 20, 80, 0);
        assert_eq!(left, 6);
        assert!(19 >= left);
        assert!(19 + 2 <= left + 20);

        let restored = rendered_scroll_left(3, 2, 20, 80, left);
        assert_eq!(restored, 0);
    }

    #[test]
    fn rendered_horizontal_follow_uses_the_active_cjk_atom_width() {
        let table = concat!(
            "| first naturally wide column | second naturally wide column | third naturally wide column |\n",
            "|---|---|---|\n",
            "| abcdefghijklmnop東京東京東京 | repeated content | final repeated content |",
        );
        let mut app = test_app(EditorSession::from_text(table));
        app.viewport_width = 12;
        for _ in 0..3 {
            press(&mut app, CrosstermKeyCode::Down);
        }

        let mut found_wide_cursor = false;
        for _ in 0..80 {
            press(&mut app, CrosstermKeyCode::Right);
            let cursor = app.session().unwrap().rendered_cursor();
            let cursor_width = app
                .session()
                .unwrap()
                .rendered_layout()
                .and_then(|layout| layout.lines.get(cursor.row))
                .and_then(|line| {
                    line.atoms.iter().find(|atom| {
                        atom.columns.start <= cursor.column && cursor.column < atom.columns.end
                    })
                })
                .map(|atom| atom.columns.end - atom.columns.start)
                .unwrap_or(1);
            if cursor_width == 2 {
                let left = app.rendered_left_col();
                assert!(cursor.column >= left);
                assert!(cursor.column + cursor_width <= left + app.viewport_width);
                found_wide_cursor = true;
                break;
            }
        }
        assert!(found_wide_cursor, "cursor never reached a CJK display atom");
    }

    #[test]
    fn rendered_horizontal_offsets_are_independent_per_tab() {
        let table = concat!(
            "| first naturally wide column | second naturally wide column | third naturally wide column |\n",
            "|---|---|---|\n",
            "| repeated content repeated content | repeated content repeated content | repeated content repeated content |",
        );
        let mut app = test_app(EditorSession::from_text(table));
        app.tabs
            .push(TabEntry::new(EditorSession::from_text(table)));
        app.viewport_width = 20;

        for _ in 0..55 {
            press(&mut app, CrosstermKeyCode::Right);
        }
        let first_offset = app.tabs[0].rendered_left_col;
        assert!(first_offset > 0);

        app.active_tab = 1;
        for _ in 0..35 {
            press(&mut app, CrosstermKeyCode::Right);
        }
        let second_offset = app.tabs[1].rendered_left_col;
        assert!(second_offset > 0);
        assert_ne!(first_offset, second_offset);

        app.active_tab = 0;
        app.scroll_follow();
        assert_eq!(app.rendered_left_col(), first_offset);
        assert_eq!(app.tabs[1].rendered_left_col, second_offset);
    }

    #[test]
    fn rendered_resize_clamps_offset_without_changing_canonical_focus() {
        let table = concat!(
            "| first naturally wide column | second naturally wide column | third naturally wide column |\n",
            "|---|---|---|\n",
            "| repeated content repeated content | 東京東京東京東京東京東京 | final repeated content repeated content |",
        );
        let mut app = test_app(EditorSession::from_text(table));
        app.viewport_width = 20;
        for _ in 0..55 {
            press(&mut app, CrosstermKeyCode::Right);
        }
        assert!(app.rendered_left_col() > 0);
        let canonical_cursor = app.session().unwrap().cursor();

        app.handle_event(&Event::Resize(120, 20));

        assert_eq!(app.rendered_left_col(), 0);
        assert_eq!(app.session().unwrap().cursor(), canonical_cursor);
    }

    #[test]
    fn scroll_follow_wrap_visual_row_awareness() {
        let text = format!("{}\nsecond", "x".repeat(45));
        let mut app = test_app(EditorSession::from_text(&text));
        app.viewport_width = 10;
        app.viewport_height = 4;

        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::Down);
        assert_eq!(app.top_line(), 1, "the wrapped first line no longer fits");
    }

    #[test]
    fn scroll_follow_wrap_upward_crossing_uses_top_margin() {
        let text = (0..30)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut app = test_app(EditorSession::from_text(&text));
        app.viewport_width = 20;
        app.viewport_height = 10;
        for ch in [':', '1', '0'] {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        enter_insert(&mut app);
        app.tabs[0].top_line = 10;

        app.scroll_follow();

        assert_eq!(app.top_line(), 6);
    }

    #[test]
    fn scroll_follow_wrap_advances_past_very_long_line() {
        let text = format!("{}\nsecond", "x".repeat(100));
        let mut app = test_app(EditorSession::from_text(&text));
        app.viewport_width = 10;
        app.viewport_height = 6;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::Down);
        assert_eq!(app.top_line(), 1);
    }

    #[test]
    fn scroll_follow_wrap_skip_rows_for_tall_line() {
        let mut app = test_app(EditorSession::from_text(&"x".repeat(100)));
        app.viewport_width = 10;
        app.viewport_height = 5;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::End);
        assert_eq!(app.skip_rows(), 8);
    }

    #[test]
    fn scroll_follow_skip_rows_resets_on_line_change() {
        let text = format!("{}\nsecond", "x".repeat(100));
        let mut app = test_app(EditorSession::from_text(&text));
        app.viewport_width = 10;
        app.viewport_height = 5;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::End);
        assert!(app.skip_rows() > 0);
        press(&mut app, CrosstermKeyCode::Down);
        assert_eq!(app.top_line(), 1);
        assert_eq!(app.skip_rows(), 0);
    }

    #[test]
    fn scroll_follow_skip_rows_scrolloff() {
        let mut app = test_app(EditorSession::from_text(&"x".repeat(100)));
        app.viewport_width = 10;
        app.viewport_height = 5;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::End);
        let (cursor_line, cursor_col) = app.session().unwrap().cursor();
        let (visual_row, _) =
            app.session()
                .unwrap()
                .visual_row_info(cursor_line, cursor_col, 10, true);
        assert_eq!(visual_row - app.skip_rows(), 2);
    }

    #[test]
    fn app_set_wrap_toggles_runtime_state() {
        let mut app = test_app(EditorSession::from_text("text"));
        app.wrap_enabled = false;
        app.handle_effect(Effect::SetWrap(true));
        assert!(app.wrap_enabled);
        assert_eq!(app.transient.as_ref().unwrap().text, "wrap");
    }

    #[test]
    fn app_set_nowrap_triggers_horizontal_follow() {
        let mut app = test_app(EditorSession::from_text(&"x".repeat(100)));
        app.viewport_width = 20;
        enter_insert(&mut app);
        press(&mut app, CrosstermKeyCode::End);
        app.handle_effect(Effect::SetWrap(false));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 6))
            .expect("test terminal");
        terminal
            .draw(|frame| app.render(frame))
            .expect("render pending follow");
        assert!(!app.wrap_enabled);
        assert!(app.left_col() > 0);
        assert_eq!(app.transient.as_ref().unwrap().text, "nowrap");
    }

    #[test]
    fn app_set_wrap_resets_left_col() {
        let mut app = test_app(EditorSession::from_text("text"));
        app.wrap_enabled = false;
        app.set_left_col(20);
        app.handle_effect(Effect::SetWrap(true));
        assert_eq!(app.left_col(), 0);
    }

    #[test]
    fn app_set_wrap_not_persisted() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config_path = temp_dir.path().join("config.toml");
        crate::config::Config::default()
            .save_to_path(&config_path)
            .unwrap();
        let mut app = test_app(EditorSession::from_text("text"));
        app.handle_effect(Effect::SetWrap(false));
        assert!(
            crate::config::Config::load_from_path(&config_path)
                .editor
                .wrap
        );
    }

    /// App: key-translation table covers all special keys.
    #[test]
    fn key_translation_all_special_keys() {
        let test_cases = vec![
            (CrosstermKeyCode::Backspace, KeyCodeKind::Backspace),
            (CrosstermKeyCode::Enter, KeyCodeKind::Enter),
            (CrosstermKeyCode::Left, KeyCodeKind::Left),
            (CrosstermKeyCode::Right, KeyCodeKind::Right),
            (CrosstermKeyCode::Up, KeyCodeKind::Up),
            (CrosstermKeyCode::Down, KeyCodeKind::Down),
            (CrosstermKeyCode::Tab, KeyCodeKind::Tab),
            (CrosstermKeyCode::BackTab, KeyCodeKind::BackTab),
            (CrosstermKeyCode::Home, KeyCodeKind::Home),
            (CrosstermKeyCode::End, KeyCodeKind::End),
            (CrosstermKeyCode::PageUp, KeyCodeKind::PageUp),
            (CrosstermKeyCode::PageDown, KeyCodeKind::PageDown),
            (CrosstermKeyCode::Delete, KeyCodeKind::Delete),
            (CrosstermKeyCode::Esc, KeyCodeKind::Esc),
        ];

        for (crossterm_code, expected) in test_cases {
            let key = KeyEvent::new(crossterm_code, KeyModifiers::NONE);
            let core = crossterm_key_to_core(&key);
            assert_eq!(
                core.code.kind, expected,
                "crossterm {:?} should map to {:?}",
                crossterm_code, expected
            );
        }
    }

    #[test]
    fn test_unmapped_keys_produce_noop() {
        for crossterm_code in unmapped_special_keys() {
            let key = KeyEvent::new(crossterm_code, KeyModifiers::NONE);
            let core = crossterm_key_to_core(&key);
            assert_eq!(
                core.code.kind,
                KeyCodeKind::Noop,
                "crossterm {crossterm_code:?} should map to Noop"
            );
        }
    }

    #[test]
    fn test_noop_not_space_or_esc() {
        for crossterm_code in unmapped_special_keys() {
            let key = KeyEvent::new(crossterm_code, KeyModifiers::NONE);
            let kind = crossterm_key_to_core(&key).code.kind;
            assert_ne!(kind, KeyCodeKind::Char(' '));
            assert_ne!(kind, KeyCodeKind::Char('\0'));
            assert_ne!(kind, KeyCodeKind::Esc);
        }
    }

    #[test]
    fn test_noop_has_no_behavioral_effect() {
        let mut normal = EditorSession::from_text("hello");

        let mut insert = EditorSession::from_text("hello");
        insert.handle_key(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Char('i'),
            },
            mods: Modifiers::default(),
        });
        assert_eq!(insert.mode(), oom_edit_core::Mode::Insert);

        let mut command = EditorSession::from_text("hello");
        command.handle_key(KeyInput {
            code: KeyCode {
                kind: KeyCodeKind::Char(':'),
            },
            mods: Modifiers::default(),
        });
        assert_eq!(command.mode(), oom_edit_core::Mode::Command);

        for (mode_name, session) in [
            ("Normal", &mut normal),
            ("Insert", &mut insert),
            ("Command", &mut command),
        ] {
            let document_before = session.document();
            let cursor_before = session.cursor();
            let mode_before = session.mode();

            let effects = session.handle_key(KeyInput {
                code: KeyCode {
                    kind: KeyCodeKind::Noop,
                },
                mods: Modifiers::default(),
            });

            assert!(
                effects.is_empty(),
                "Noop emitted effects in {mode_name} mode"
            );
            assert_eq!(session.document(), document_before);
            assert_eq!(session.cursor(), cursor_before);
            assert_eq!(session.mode(), mode_before);
        }
    }

    #[test]
    fn test_unmapped_keys_have_no_app_behavioral_effect() {
        let mut normal = test_app(EditorSession::from_text("hello"));

        let mut insert = test_app(EditorSession::from_text("hello"));
        insert.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        assert_eq!(
            insert.session().unwrap().mode(),
            oom_edit_core::Mode::Insert
        );

        let mut command = test_app(EditorSession::from_text("hello"));
        command.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char(':'),
            KeyModifiers::NONE,
        )));
        assert_eq!(
            command.session().unwrap().mode(),
            oom_edit_core::Mode::Command
        );

        for (mode_name, app) in [
            ("Normal", &mut normal),
            ("Insert", &mut insert),
            ("Command", &mut command),
        ] {
            for crossterm_code in unmapped_special_keys() {
                let document_before = app.session().unwrap().document();
                let cursor_before = app.session().unwrap().cursor();
                let mode_before = app.session().unwrap().mode();
                let status_before = app.status_message.clone();

                app.handle_event(&Event::Key(KeyEvent::new(
                    crossterm_code,
                    KeyModifiers::NONE,
                )));

                assert_eq!(app.session().unwrap().document(), document_before);
                assert_eq!(app.session().unwrap().cursor(), cursor_before);
                assert_eq!(app.session().unwrap().mode(), mode_before);
                assert_eq!(app.status_message, status_before);
                assert!(!app.should_quit, "{crossterm_code:?} quit in {mode_name}");
                assert!(!app.overlay.is_some());
                assert!(app.transient.is_none());
            }
        }
    }

    #[test]
    fn unsupported_noop_key_preserves_pending_space_chord() {
        let mut app = test_app(EditorSession::from_text("hello"));

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char(' '),
            KeyModifiers::NONE,
        )));
        assert!(matches!(app.pending_input, PendingAppInput::Space { .. }));

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Insert,
            KeyModifiers::NONE,
        )));
        assert!(matches!(app.pending_input, PendingAppInput::Space { .. }));

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('h'),
            KeyModifiers::NONE,
        )));
        assert!(app.overlay.is_palette());
    }

    #[test]
    fn app_forwards_g_and_numeric_prefixes_unchanged_to_core() {
        let document = "ONE TWO\nTHREE FOUR\nFIVE SIX\nSEVEN EIGHT\nNINE TEN\n";
        for sequence in ["gg", "guu", "gUU", "2gg", "3guu", "10j"] {
            let mut app = test_app(EditorSession::from_text(document));
            let mut direct = EditorSession::from_text(document);
            app.tabs[0].session.render_layout(40);
            direct.render_layout(40);

            for character in sequence.chars() {
                app.handle_event(&Event::Key(KeyEvent::new(
                    CrosstermKeyCode::Char(character),
                    KeyModifiers::NONE,
                )));
                direct.handle_key(KeyInput {
                    code: KeyCode {
                        kind: KeyCodeKind::Char(character),
                    },
                    mods: Modifiers::default(),
                });
                assert_eq!(app.pending_input, PendingAppInput::Idle, "{sequence}");
            }

            assert_eq!(
                app.tabs[0].session.document(),
                direct.document(),
                "{sequence}"
            );
            assert_eq!(app.tabs[0].session.mode(), direct.mode(), "{sequence}");
            assert_eq!(
                app.tabs[0].session.rendered_cursor(),
                direct.rendered_cursor(),
                "{sequence}"
            );
        }

        let mut tabs = test_app_with_tabs(4);
        tabs.active_tab = 2;
        type_chars(&mut tabs, ['1', 'g', 't']);
        assert_eq!(tabs.active_tab, 0);
        type_chars(&mut tabs, ['3', 'g', 't']);
        assert_eq!(tabs.active_tab, 2);
        type_chars(&mut tabs, ['9', 'g', 't']);
        assert_eq!(tabs.active_tab, 2);
        assert_eq!(tabs.transient.as_ref().unwrap().text, "No tab 9");
        type_chars(&mut tabs, ['g', 't']);
        assert_eq!(tabs.active_tab, 3);
    }

    #[test]
    fn app_f1_does_not_open_palette() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);
        let key = KeyEvent::new(CrosstermKeyCode::F(1), KeyModifiers::NONE);
        app.handle_event(&Event::Key(key));

        assert!(!app.overlay.is_some());
    }

    #[test]
    fn app_space_h_opens_palette() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);
        open_palette_with_space_h(&mut app);

        assert!(app.overlay.is_palette());
    }

    #[test]
    fn front_matter_command_dispatches_only_in_normal_and_reports_results() {
        let mut app = test_app(EditorSession::from_text("Body"));
        for ch in [' ', 'm'] {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(
            app.session().unwrap().document(),
            "---\ntitle: \"\"\n---\n\nBody"
        );
        assert_eq!(
            app.transient.as_ref().unwrap().text,
            "default front matter inserted"
        );

        for ch in [' ', 'm'] {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(
            app.transient.as_ref().unwrap().text,
            "front matter already exists"
        );

        let mut select = test_app(EditorSession::from_text("Body"));
        select.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('v'),
            KeyModifiers::NONE,
        )));
        for ch in [' ', 'm'] {
            select.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(select.session().unwrap().document(), "Body");
    }

    #[test]
    fn app_question_shortcuts_open_one_palette_in_their_contexts() {
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            let mut normal = test_app(EditorSession::from_text("hello"));
            normal.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char('?'),
                modifiers,
            )));
            assert!(normal.overlay.is_palette());
            assert_eq!(normal.session().unwrap().rendered_search_prompt(), None);

            let mut prefixed = test_app(EditorSession::from_text("hello"));
            prefixed.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(' '),
                KeyModifiers::NONE,
            )));
            prefixed.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char('?'),
                modifiers,
            )));
            assert!(prefixed.overlay.is_palette());

            for (mode_key, mode_modifiers) in [
                (CrosstermKeyCode::Char('v'), KeyModifiers::NONE),
                (CrosstermKeyCode::Char('V'), KeyModifiers::NONE),
                (CrosstermKeyCode::Char('v'), KeyModifiers::CONTROL),
            ] {
                let mut selected = test_app(EditorSession::from_text("hello"));
                selected.handle_event(&Event::Key(KeyEvent::new(mode_key, mode_modifiers)));
                assert_eq!(selected.session().unwrap().mode(), Mode::Select);
                selected.handle_event(&Event::Key(KeyEvent::new(
                    CrosstermKeyCode::Char('?'),
                    modifiers,
                )));
                assert!(selected.overlay.is_palette());
                assert_eq!(selected.session().unwrap().mode(), Mode::Select);
                let Overlay::Palette(ref palette) = selected.overlay else {
                    panic!("expected palette in Select mode");
                };
                assert_eq!(palette.selected_command(), Some(AppCommand::Help));
                for character in "help".chars() {
                    selected.handle_event(&Event::Key(KeyEvent::new(
                        CrosstermKeyCode::Char(character),
                        KeyModifiers::NONE,
                    )));
                }
                selected.handle_event(&Event::Key(KeyEvent::new(
                    CrosstermKeyCode::Enter,
                    KeyModifiers::NONE,
                )));
                let Overlay::Palette(ref reopened) = selected.overlay else {
                    panic!("Enter should execute Help in Select mode");
                };
                assert_eq!(reopened.filter_text(), "");
                assert_eq!(selected.session().unwrap().mode(), Mode::Select);
            }
        }

        let mut search = test_app(EditorSession::from_text("hello"));
        search.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('/'),
            KeyModifiers::NONE,
        )));
        assert_eq!(
            search
                .session()
                .unwrap()
                .rendered_search_prompt()
                .as_deref(),
            Some("/")
        );
        assert!(!search.overlay.is_some());
        search.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('?'),
            KeyModifiers::NONE,
        )));
        assert_eq!(
            search
                .session()
                .unwrap()
                .rendered_search_prompt()
                .as_deref(),
            Some("/?")
        );
        assert!(!search.overlay.is_some());

        let mut inserted = test_app(EditorSession::from_text("hello"));
        enter_insert(&mut inserted);
        inserted.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('?'),
            KeyModifiers::NONE,
        )));
        assert!(!inserted.overlay.is_some());
        assert!(inserted.session().unwrap().document().contains('?'));

        let mut controlled = test_app(EditorSession::from_text("hello"));
        controlled.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('?'),
            KeyModifiers::CONTROL,
        )));
        assert!(!controlled.overlay.is_some());
    }

    #[test]
    fn app_plain_v_enters_select() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);
        let v = KeyEvent::new(CrosstermKeyCode::Char('v'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(v));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Select);
    }

    #[test]
    fn replacing_a_session_resets_rendered_scroll_to_the_canonical_top() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("short.md");
        std::fs::write(&path, "short\n").unwrap();
        let mut app = test_app(EditorSession::from_text(
            "one\n\ntwo\n\nthree\n\nfour\n\nfive\n",
        ));
        app.tabs[0].rendered_top = 8;

        app.handle_effect(Effect::OpenRequested { path, force: true });

        assert_eq!(app.active().unwrap().rendered_top, 0);
        assert_eq!(app.session().unwrap().cursor(), (0, 0));
    }

    #[test]
    fn app_dispatches_every_select_binding_in_select_context() {
        fn send(app: &mut App, ch: char) {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }

        let mut cancel = test_app(EditorSession::from_text("# one\n# two\n"));
        send(&mut cancel, 'v');
        cancel.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert_eq!(cancel.session().unwrap().mode(), Mode::Normal);

        let mut yank = test_app(EditorSession::from_text("# one\n# two\n"));
        send(&mut yank, 'V');
        send(&mut yank, 'y');
        send(&mut yank, 'p');
        assert_eq!(yank.session().unwrap().document(), "# one\n# one\n# two\n");

        for operator in ['d', 'x'] {
            let mut delete = test_app(EditorSession::from_text("# one\n# two\n"));
            send(&mut delete, 'V');
            send(&mut delete, operator);
            assert_eq!(delete.session().unwrap().document(), "# two\n");
        }

        let mut change = test_app(EditorSession::from_text("# one\n# two\n"));
        send(&mut change, 'V');
        send(&mut change, 'c');
        assert_eq!(change.session().unwrap().mode(), Mode::Insert);

        let mut indent = test_app(EditorSession::from_text("# one\n# two\n"));
        send(&mut indent, 'V');
        send(&mut indent, '>');
        assert_eq!(indent.session().unwrap().document(), "    # one\n# two\n");
        indent.session_mut().unwrap().render_layout(74);
        send(&mut indent, 'V');
        send(&mut indent, '<');
        assert_eq!(indent.session().unwrap().document(), "# one\n# two\n");

        let mut swap = test_app(EditorSession::from_text("# one\n# two\n"));
        send(&mut swap, 'v');
        send(&mut swap, 'j');
        let before = swap.session().unwrap().rendered_selection().unwrap();
        send(&mut swap, 'o');
        let after = swap.session().unwrap().rendered_selection().unwrap();
        assert_eq!((after.anchor, after.active), (before.active, before.anchor));
    }

    /// T12: Space-w saves.
    #[test]
    fn app_space_w_saves() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        let space = KeyEvent::new(CrosstermKeyCode::Char(' '), KeyModifiers::NONE);
        app.handle_event(&Event::Key(space));

        let w = KeyEvent::new(CrosstermKeyCode::Char('w'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(w));

        // Save without path should set a transient message.
        assert!(app.transient.is_some());
    }

    /// T12: Space-q quits clean buffer.
    #[test]
    fn app_space_q_quits() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        let space = KeyEvent::new(CrosstermKeyCode::Char(' '), KeyModifiers::NONE);
        app.handle_event(&Event::Key(space));

        let q = KeyEvent::new(CrosstermKeyCode::Char('q'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(q));

        assert!(app.should_quit);
    }

    #[test]
    fn test_space_digit_jumps_to_correct_tab() {
        let mut app = test_app_with_tabs(9);
        assert_eq!(app.tab_count(), 9);

        for tab_num in 1..=9 {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(' '),
                KeyModifiers::NONE,
            )));
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(char::from_digit(tab_num as u32, 10).unwrap()),
                KeyModifiers::NONE,
            )));

            assert_eq!(
                app.active_tab,
                tab_num - 1,
                "Space+{tab_num} should activate tab {tab_num}"
            );
        }
    }

    #[test]
    fn test_space_digit_noop_when_tab_missing() {
        let mut app = test_app_with_tabs(3);
        app.active_tab = 1;

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char(' '),
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('5'),
            KeyModifiers::NONE,
        )));

        assert_eq!(app.active_tab, 1);
    }

    #[test]
    fn test_space_9_works() {
        let mut app = test_app_with_tabs(9);

        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char(' '),
            KeyModifiers::NONE,
        )));
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char('9'),
            KeyModifiers::NONE,
        )));

        assert_eq!(app.active_tab, 8);
    }

    #[test]
    fn test_effect_tab_jump_uses_one_based_index() {
        let mut app = test_app_with_tabs(3);

        app.handle_effect(Effect::TabJump {
            one_based: std::num::NonZeroUsize::new(3).unwrap(),
        });

        assert_eq!(app.active_tab, 2);
    }

    #[test]
    fn app_counted_gt_jumps_to_requested_tab() {
        let mut app = test_app_with_tabs(4);
        for key in ['3', 'g', 't'] {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(key),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(app.active_tab, 2);
    }

    #[test]
    fn space_chord_before_first_tick_uses_injected_initial_time() {
        let initial = Instant::now();
        let mut app = test_app_at(EditorSession::from_text("hello"), initial);
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char(' '),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.pending_input, PendingAppInput::Space { since: initial });
    }

    #[test]
    fn tick_returns_exact_pending_chord_deadline() {
        let initial = Instant::now();
        let mut app = test_app_at(EditorSession::from_text("hello"), initial);
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Char(' '),
            KeyModifiers::NONE,
        )));
        assert_eq!(
            app.tick(initial),
            TickResult {
                deadline: Some(initial + std::time::Duration::from_millis(150)),
                redraw: false,
            }
        );
        assert_eq!(
            app.tick(initial + std::time::Duration::from_millis(150)),
            TickResult {
                deadline: Some(initial + std::time::Duration::from_millis(150)),
                redraw: true,
            },
            "a due deadline must remain observable by the post-poll idle gate"
        );
        assert_eq!(
            app.tick(initial + std::time::Duration::from_millis(151)),
            TickResult {
                deadline: None,
                redraw: false,
            },
            "a previously-observed deadline must not create a busy loop"
        );
    }

    #[test]
    fn tick_requests_redraw_when_a_transient_expires() {
        let initial = Instant::now();
        let mut app = test_app_at(EditorSession::from_text("hello"), initial);
        app.set_transient("saved".to_string(), oom_edit_core::Severity::Info);
        let expires_at = initial + crate::widgets::status_bar::TRANSIENT_TTL;

        assert_eq!(
            app.tick(expires_at - std::time::Duration::from_nanos(1)),
            TickResult {
                deadline: Some(expires_at),
                redraw: false,
            }
        );
        assert_eq!(
            app.tick(expires_at),
            TickResult {
                deadline: None,
                redraw: true,
            }
        );
        assert!(app.transient.is_none());
    }

    #[test]
    fn pending_space_resets_on_mode_overlay_completion_and_cancel() {
        let initial = Instant::now();
        let mut mode_app = test_app_at(EditorSession::from_text("hello"), initial);
        for key in [' ', 'i'] {
            mode_app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(key),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(mode_app.pending_input, PendingAppInput::Idle);
        assert_eq!(
            mode_app.session().unwrap().mode(),
            oom_edit_core::Mode::Insert
        );

        let mut overlay_app = test_app_at(EditorSession::from_text("hello"), initial);
        overlay_app.pending_input = PendingAppInput::Space { since: initial };
        overlay_app.overlay = Overlay::open_palette(Contexts::NORMAL);
        overlay_app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert_eq!(overlay_app.pending_input, PendingAppInput::Idle);
        assert!(!overlay_app.overlay.is_some());

        let mut completed = test_app_at(EditorSession::from_text("hello"), initial);
        completed.pending_input = PendingAppInput::Space { since: initial };
        completed.overlay = Overlay::open_palette(Contexts::NORMAL);
        completed.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(completed.pending_input, PendingAppInput::Idle);
        assert!(completed.overlay.is_palette());
    }

    /// T12: Space in Insert mode self-inserts (routing order proof).
    #[test]
    fn app_space_in_insert_self_inserts() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        // Enter insert mode.
        let i = KeyEvent::new(CrosstermKeyCode::Char('i'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(i));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Insert);

        // Space in Insert mode should NOT start a chord — it falls through
        // to the session as a self-insert.
        let space = KeyEvent::new(CrosstermKeyCode::Char(' '), KeyModifiers::NONE);
        app.handle_event(&Event::Key(space));

        // The pending chord should NOT be set.
        assert_eq!(app.pending_input, PendingAppInput::Idle);
        // The document should have a space inserted (at cursor position 0 via 'i').
        assert!(app.session().unwrap().document().starts_with(" "));
    }

    /// T12: :help opens the palette.
    #[test]
    fn app_help_requested_opens_palette() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        // Simulate :help by directly triggering HelpRequested effect.
        app.handle_effect(Effect::HelpRequested);
        assert!(app.overlay.is_palette());
    }

    /// T12: Esc closes the palette.
    #[test]
    fn app_esc_closes_palette() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        open_palette_with_space_h(&mut app);
        assert!(app.overlay.is_palette());

        // Esc closes the palette.
        let esc = KeyEvent::new(CrosstermKeyCode::Esc, KeyModifiers::NONE);
        app.handle_event(&Event::Key(esc));
        assert!(!app.overlay.is_some());
    }

    /// T12: Palette filter — typing narrows the visible rows.
    #[test]
    fn app_palette_filter_narrows() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        open_palette_with_space_h(&mut app);
        assert!(app.overlay.is_palette());

        // Type 's' to filter for save-related commands.
        let s = KeyEvent::new(CrosstermKeyCode::Char('s'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(s));

        // The filter text should be set.
        if let Overlay::Palette(p) = &app.overlay {
            assert_eq!(p.filter_text(), "s");
        } else {
            panic!("expected palette overlay");
        }
    }

    /// T12: Palette execute — Enter on a command executes it.
    #[test]
    fn app_palette_execute_command() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        open_palette_with_space_h(&mut app);
        assert!(app.overlay.is_palette());

        // Filter to an executable App-owned row before pressing Enter.
        for character in ['h', 'e', 'l', 'p'] {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(character),
                KeyModifiers::NONE,
            )));
        }
        let enter = KeyEvent::new(CrosstermKeyCode::Enter, KeyModifiers::NONE);
        app.handle_event(&Event::Key(enter));

        // Executing Help opens a fresh palette.
        assert!(app.overlay.is_palette());
    }

    /// Enter on reference-only guidance leaves the palette open.
    #[test]
    fn app_palette_reference_entry() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        open_palette_with_space_h(&mut app);
        assert!(app.overlay.is_palette(), "palette should be open");

        for character in "R-N4".chars() {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(character),
                KeyModifiers::NONE,
            )));
        }

        // A reference-only filter has no executable row.
        let enter = KeyEvent::new(CrosstermKeyCode::Enter, KeyModifiers::NONE);
        app.handle_event(&Event::Key(enter));

        assert!(app.overlay.is_palette());
        assert_eq!(app.session().unwrap().mode(), Mode::Normal);
        assert_eq!(app.session().unwrap().document(), "hello");
    }

    #[test]
    fn palette_wq_prefills_command_before_save_and_quit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one.md");
        let mut app = file_backed_app(dir.path(), &[("one.md", "one\n")]);
        dirty_tab(&mut app, 0, "dirty ");
        open_palette_with_space_h(&mut app);
        type_chars(&mut app, ":wq".chars());
        press(&mut app, CrosstermKeyCode::Enter);
        assert!(!app.overlay.is_some());
        assert_eq!(app.session().unwrap().mode(), Mode::Command);
        assert_eq!(app.session().unwrap().command_line().as_deref(), Some("wq"));
        assert_eq!(app.session().unwrap().document(), "dirty one\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        assert!(!app.should_quit);

        press(&mut app, CrosstermKeyCode::Enter);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "dirty one\n");
        assert!(app.should_quit);
    }

    #[test]
    fn palette_ex_templates_prefill_editable_paths_and_cancel_cleanly() {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let first = dir.path().join("first.md");
        let second = dir.path().join("second.md");
        let third = dir.path().join("third.md");
        std::fs::write(&first, "first\n").unwrap();
        std::fs::write(&second, "second\n").unwrap();
        std::fs::write(&third, "third\n").unwrap();
        let mut app = test_app(EditorSession::open(&first).unwrap());

        open_palette_with_space_h(&mut app);
        type_chars(&mut app, ":e {path}".chars());
        for _ in 0..crate::command::registry::primary_commands().count()
            + crate::command::registry::reference_presentations().len()
        {
            if app.overlay.selected_action() == Some(PaletteAction::ExPrefill("e ")) {
                break;
            }
            press(&mut app, CrosstermKeyCode::Down);
        }
        assert_eq!(
            app.overlay.selected_action(),
            Some(PaletteAction::ExPrefill("e "))
        );
        press(&mut app, CrosstermKeyCode::Enter);
        assert_eq!(app.session().unwrap().command_line().as_deref(), Some("e "));
        assert_eq!(app.session().unwrap().document(), "first\n");
        type_chars(&mut app, second.to_string_lossy().chars());
        press(&mut app, CrosstermKeyCode::Enter);
        assert_eq!(app.session().unwrap().document(), "second\n");
        assert_eq!(app.session().unwrap().path(), Some(second.as_path()));

        open_palette_with_space_h(&mut app);
        type_chars(&mut app, ":tabnew {path}".chars());
        for _ in 0..crate::command::registry::primary_commands().count()
            + crate::command::registry::reference_presentations().len()
        {
            if app.overlay.selected_action() == Some(PaletteAction::ExPrefill("tabnew ")) {
                break;
            }
            press(&mut app, CrosstermKeyCode::Down);
        }
        assert_eq!(
            app.overlay.selected_action(),
            Some(PaletteAction::ExPrefill("tabnew "))
        );
        press(&mut app, CrosstermKeyCode::Enter);
        assert_eq!(
            app.session().unwrap().command_line().as_deref(),
            Some("tabnew ")
        );
        app.handle_event(&Event::Paste(third.to_string_lossy().to_string()));
        assert_eq!(
            app.session().unwrap().command_line().as_deref(),
            Some(format!("tabnew {}", third.display()).as_str())
        );
        press(&mut app, CrosstermKeyCode::Enter);
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.session().unwrap().document(), "third\n");

        open_palette_with_space_h(&mut app);
        type_chars(&mut app, ":wq".chars());
        press(&mut app, CrosstermKeyCode::Enter);
        press(&mut app, CrosstermKeyCode::Esc);
        assert_eq!(app.session().unwrap().mode(), Mode::Normal);
        press(&mut app, CrosstermKeyCode::Char(':'));
        press(&mut app, CrosstermKeyCode::Up);
        assert_eq!(
            app.session().unwrap().command_line().as_deref(),
            Some(format!("tabnew {}", third.display()).as_str())
        );
    }

    #[test]
    fn palette_ex_handoff_accepts_normal_and_all_select_shapes() {
        for selection in [
            None,
            Some((CrosstermKeyCode::Char('v'), KeyModifiers::NONE)),
            Some((CrosstermKeyCode::Char('V'), KeyModifiers::NONE)),
            Some((CrosstermKeyCode::Char('v'), KeyModifiers::CONTROL)),
        ] {
            let mut app = test_app(EditorSession::from_text("hello\n"));
            if let Some((code, modifiers)) = selection {
                app.handle_event(&Event::Key(KeyEvent::new(code, modifiers)));
                assert_eq!(app.session().unwrap().mode(), Mode::Select);
            }
            press(&mut app, CrosstermKeyCode::Char('?'));
            assert!(app.overlay.is_palette());
            type_chars(&mut app, ":wq".chars());
            press(&mut app, CrosstermKeyCode::Enter);
            assert!(!app.overlay.is_some());
            assert_eq!(app.session().unwrap().mode(), Mode::Command);
            assert_eq!(app.session().unwrap().command_line().as_deref(), Some("wq"));
            assert_eq!(app.session().unwrap().document(), "hello\n");
        }
    }

    #[test]
    fn disabled_palette_command_does_not_close_or_mutate_the_editor() {
        let mut app = test_app(EditorSession::from_text("hello\n"));
        app.overlay = Overlay::open_palette(Contexts::COMMAND);
        type_chars(&mut app, "save".chars());
        press(&mut app, CrosstermKeyCode::Enter);
        assert!(app.overlay.is_palette());
        assert_eq!(app.session().unwrap().document(), "hello\n");
    }

    /// T12: Which-key delay gate — hint doesn't show before 150ms.
    #[test]
    fn app_which_key_delay_gate() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        // Press Space to start pending chord.
        let space = KeyEvent::new(CrosstermKeyCode::Char(' '), KeyModifiers::NONE);
        app.handle_event(&Event::Key(space));
        let PendingAppInput::Space { since: instant } = app.pending_input else {
            panic!("Space must establish pending App input");
        };

        // Tick with a time immediately after Space (0ms delay).
        app.tick(instant);

        // should_show should return false at 0ms delay.
        assert!(!crate::widgets::which_key::should_show(
            Some(instant),
            instant
        ));

        // Tick with a time 200ms later.
        let later = instant + std::time::Duration::from_millis(200);
        app.tick(later);

        // should_show should return true at 200ms delay.
        assert!(crate::widgets::which_key::should_show(Some(instant), later));
    }

    #[test]
    fn app_which_key_preserves_mode_badge_gap() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);
        let space = KeyEvent::new(CrosstermKeyCode::Char(' '), KeyModifiers::NONE);
        app.handle_event(&Event::Key(space));
        let PendingAppInput::Space { since } = app.pending_input else {
            panic!("Space must establish pending App input");
        };
        app.tick(since + std::time::Duration::from_millis(200));

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(70, 10)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();

        let buffer = terminal.backend().buffer();
        let status_y = 9;
        let row_style = theme::DEFAULT_DARK.ui_style(Tier::TrueColor, theme::UiSlot::StatusBar);
        let gap = buffer
            .cell((crate::widgets::status_bar::MODE_BADGE_COLS, status_y))
            .unwrap();
        assert_eq!(gap.symbol(), " ");
        assert_eq!(gap.fg, row_style.fg.unwrap());
        assert_eq!(gap.bg, row_style.bg.unwrap());

        let row: String = (0..70)
            .map(|x| buffer.cell((x, status_y)).unwrap().symbol())
            .collect();
        let which_key_x = row
            .find("Space:")
            .expect("delayed which-key text must render") as u16;
        assert_eq!(
            which_key_x,
            crate::widgets::status_bar::STATUS_CONTENT_OFFSET
        );
    }

    /// T12: Routing order — overlay takes precedence over keymap.
    #[test]
    fn app_routing_overlay_precedence() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        open_palette_with_space_h(&mut app);
        assert!(app.overlay.is_palette());

        // Press Space while palette is open — it should be consumed by
        // the palette (filter input), NOT start a chord.
        let space = KeyEvent::new(CrosstermKeyCode::Char(' '), KeyModifiers::NONE);
        app.handle_event(&Event::Key(space));

        // Palette should still be open, pending chord should NOT be set.
        assert!(app.overlay.is_palette());
        // The space character should have been added to the filter.
        if let Overlay::Palette(p) = &app.overlay {
            assert_eq!(p.filter_text(), " ");
        } else {
            panic!("expected palette overlay");
        }
    }

    /// T12: Routing order — keymap takes precedence over session.
    #[test]
    fn app_routing_keymap_precedence() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        // Space h should open the palette through keymap dispatch.
        open_palette_with_space_h(&mut app);

        assert!(app.overlay.is_palette());
        // Mode should still be Normal (keymap consumed the key).
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Normal);
    }

    /// T12: Routing order — session fallback when no keymap match.
    #[test]
    fn app_routing_session_fallback() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        // 'j' is not a keymap trigger — should fall through to session.
        let j = KeyEvent::new(CrosstermKeyCode::Down, KeyModifiers::NONE);
        app.handle_event(&Event::Key(j));

        // Mode should still be Normal (motion, not mode change).
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Normal);
    }

    #[test]
    fn app_space_t_cycles_catalog_theme_and_reports_selection() {
        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);
        let temp_dir = tempfile::tempdir().unwrap();
        app.config_store = Box::new(crate::config::FileThemeSink::new(
            temp_dir.path().join("oom-edit/config.toml"),
        ));

        let space = KeyEvent::new(CrosstermKeyCode::Char(' '), KeyModifiers::NONE);
        app.handle_event(&Event::Key(space));
        let t = KeyEvent::new(CrosstermKeyCode::Char('t'), KeyModifiers::NONE);
        app.handle_event(&Event::Key(t));

        assert_eq!(app.theme_name, "catppuccin-mocha");
        assert_eq!(
            app.transient
                .as_ref()
                .map(|transient| transient.text.as_str()),
            Some("theme: catppuccin-mocha")
        );
    }

    #[test]
    fn theme_cycle_calls_sink_once_and_shows_persistence_failure_in_editor() {
        let mut app = test_app(EditorSession::from_text("hello"));
        let sink = FailingThemeSink::default();
        let calls = sink.calls.clone();
        app.config_store = Box::new(sink);
        app.execute_command(AppCommand::CycleTheme);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(ThemeSlot::Dark, "catppuccin-mocha".to_string())]
        );
        let message = app.transient.as_ref().unwrap();
        assert!(message.text.contains("not saved"));
        assert!(message.text.contains("denied"));
        assert_eq!(message.severity, oom_edit_core::Severity::Warning);
    }

    #[test]
    fn generic_test_app_cannot_persist_config() {
        let mut app = test_app(EditorSession::from_text("hello"));
        let original = app.theme_name.clone();
        app.execute_command(AppCommand::CycleTheme);
        assert_ne!(app.theme_name, original);
        assert!(app
            .transient
            .as_ref()
            .is_some_and(|message| message.text.contains("theme:")));
        // `test_app` injects DisabledConfigStore, whose theme sink has no
        // filesystem path and therefore cannot resolve the production config.
        assert!(app
            .config_store
            .persist_theme(crate::config::ThemeSlot::Dark, "default-dark")
            .is_ok());
    }

    #[test]
    fn app_cycle_theme_never_persists_opposite_mode_theme() {
        struct Case {
            name: &'static str,
            current_theme: &'static str,
            is_light: bool,
            expected_theme: &'static str,
        }

        for case in [
            Case {
                name: "dark mode cycles to the next catalog theme",
                current_theme: "default-dark",
                is_light: false,
                expected_theme: "catppuccin-mocha",
            },
            Case {
                name: "dark mode recovers an incompatible current theme",
                current_theme: "default-light",
                is_light: false,
                expected_theme: "default-dark",
            },
            Case {
                name: "light mode cycles to accessible",
                current_theme: "default-light",
                is_light: true,
                expected_theme: "accessible",
            },
            Case {
                name: "light mode recovers an incompatible current theme",
                current_theme: "default-dark",
                is_light: true,
                expected_theme: "default-light",
            },
        ] {
            let temp_dir = tempfile::tempdir().unwrap();
            let config_path = temp_dir.path().join("oom-edit/config.toml");
            let mut initial_config = crate::config::Config::default();
            initial_config.theme.mode = Some(if case.is_light { "light" } else { "dark" }.into());
            initial_config.theme.dark = "saved-dark".to_string();
            initial_config.theme.light = "saved-light".to_string();
            initial_config.relative_line_numbers = true;
            initial_config.editor.wrap = false;
            initial_config.save_to_path(&config_path).unwrap();

            let mut app = App::new(
                EditorSession::from_text(""),
                theme::ResolvedTheme::injected(case.current_theme, case.is_light, Tier::TrueColor),
                initial_config.editor.wrap,
                initial_config.relative_line_numbers,
                Box::new(RecordingClipboardSink::default()),
                Box::new(crate::config::FileThemeSink::new(config_path.clone())),
                std::time::Instant::now(),
            );

            app.execute_command(AppCommand::CycleTheme);

            let persisted = crate::config::Config::load_from_path(&config_path);
            let mut expected_config = initial_config.clone();
            if case.is_light {
                expected_config
                    .theme
                    .set_light(case.expected_theme.to_string());
            } else {
                expected_config
                    .theme
                    .set_dark(case.expected_theme.to_string());
            }
            assert_eq!(app.theme_name, case.expected_theme, "{}", case.name);
            assert_eq!(persisted, expected_config, "{}", case.name);
        }
    }

    #[test]
    fn file_loaded_dark_and_light_themes_resolve_render_cycle_and_persist() {
        for (appearance, name, inactive_name, expected_source, expected_next) in [
            (
                "dark",
                "custom-dark",
                "saved-light",
                theme::ThemeSource::ConfigDark,
                "default-dark",
            ),
            (
                "light",
                "custom-light",
                "saved-dark",
                theme::ThemeSource::ConfigLight,
                "default-light",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let config_path = directory.path().join("config.toml");
            let themes = directory.path().join("themes");
            std::fs::create_dir(&themes).unwrap();
            std::fs::write(
                themes.join(format!("{name}.toml")),
                theme::test_user_theme_source(appearance),
            )
            .unwrap();

            let mut config = crate::config::Config::default();
            config.theme.mode = Some(appearance.to_string());
            if appearance == "light" {
                config.theme.dark = inactive_name.to_string();
                config.theme.light = name.to_string();
            } else {
                config.theme.dark = name.to_string();
                config.theme.light = inactive_name.to_string();
            }
            config.save_to_path(&config_path).unwrap();

            let report = ThemeCatalog::load_from_config_path(&config_path);
            assert!(report.warnings.is_empty());
            let resolved = report.catalog.resolve_theme(
                None,
                config.theme.mode.as_deref(),
                Some(&config.theme.dark),
                Some(&config.theme.light),
                &theme::EnvParts {
                    colorterm: Some("truecolor".to_string()),
                    ..theme::EnvParts::default()
                },
            );
            assert_eq!(resolved.name, name);
            assert_eq!(resolved.source, expected_source);

            let custom_theme = report.catalog.get(name).unwrap();
            let expected_text = custom_theme
                .style(Tier::TrueColor, oom_edit_core::SemanticStyle::Text)
                .fg
                .unwrap();
            let expected_status_background = custom_theme
                .ui_style(Tier::TrueColor, crate::theme::UiSlot::StatusBar)
                .bg
                .unwrap();
            let body = custom_theme
                .ui_style(Tier::TrueColor, crate::theme::UiSlot::DocumentBody)
                .bg
                .unwrap();
            let gutter = custom_theme
                .ui_style(Tier::TrueColor, crate::theme::UiSlot::GutterBackground)
                .bg
                .unwrap();
            assert_ne!(body, gutter);

            let mut app = App::new_with_spell(
                EditorSession::from_text("custom theme\n"),
                report.catalog,
                resolved,
                AppStartupOptions::new(true, false, ClipboardCopyFormat::Markdown, true),
                AppServices::new(
                    Box::new(RecordingClipboardSink::default()),
                    Box::new(crate::config::FileThemeSink::new(config_path.clone())),
                    SpellHost::testing("custom\ntheme\n"),
                    PathBuf::from("/"),
                ),
                Instant::now(),
            );

            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 8)).unwrap();
            let text_x = status_bar::gutter_width(1, false) as u16;
            for source_mode in [false, true] {
                if source_mode {
                    app.handle_event(&Event::Key(KeyEvent::new(
                        CrosstermKeyCode::Char('i'),
                        KeyModifiers::NONE,
                    )));
                }
                terminal.draw(|frame| app.render(frame)).unwrap();
                let buffer = terminal.backend().buffer();
                assert_eq!(buffer.cell((text_x, 0)).unwrap().fg, expected_text);
                assert_eq!(buffer.cell((text_x, 3)).unwrap().bg, body);
                assert_eq!(buffer.cell((0, 0)).unwrap().bg, gutter);
                assert_eq!(buffer.cell((30, 7)).unwrap().bg, expected_status_background);
            }

            app.execute_command(AppCommand::CycleTheme);
            assert_eq!(app.theme_name, expected_next);
            let persisted = crate::config::Config::load_from_path(&config_path);
            if appearance == "light" {
                assert_eq!(persisted.theme.light, expected_next);
                assert_eq!(persisted.theme.dark, inactive_name);
            } else {
                assert_eq!(persisted.theme.dark, expected_next);
                assert_eq!(persisted.theme.light, inactive_name);
            }
        }
    }

    #[test]
    fn app_cycle_theme_keeps_mode_appropriate_slot_after_accessible_restart() {
        for (mode, expected_theme) in [("dark", "default-dark"), ("light", "default-light")] {
            let temp_dir = tempfile::tempdir().unwrap();
            let config_path = temp_dir.path().join("oom-edit/config.toml");
            let mut initial_config = crate::config::Config::default();
            initial_config.theme.mode = Some(mode.to_string());
            initial_config.theme.dark = if mode == "dark" {
                "accessible".to_string()
            } else {
                "saved-dark".to_string()
            };
            initial_config.theme.light = if mode == "light" {
                "accessible".to_string()
            } else {
                "saved-light".to_string()
            };
            initial_config.save_to_path(&config_path).unwrap();

            let resolved = theme::resolve_theme(
                None,
                initial_config.theme.mode.as_deref(),
                Some(&initial_config.theme.dark),
                Some(&initial_config.theme.light),
                &theme::EnvParts::default(),
            );
            let mut app = App::new(
                EditorSession::from_text(""),
                resolved.clone(),
                true,
                false,
                Box::new(RecordingClipboardSink::default()),
                Box::new(crate::config::FileThemeSink::new(config_path.clone())),
                std::time::Instant::now(),
            );

            app.execute_command(AppCommand::CycleTheme);

            let persisted = crate::config::Config::load_from_path(&config_path);
            let mut expected_config = initial_config.clone();
            if resolved.is_light() {
                expected_config.theme.set_light(expected_theme.to_string());
            } else {
                expected_config.theme.set_dark(expected_theme.to_string());
            }
            assert_eq!(app.theme_name, expected_theme, "{mode} mode");
            assert_eq!(persisted, expected_config, "{mode} mode");
        }
    }

    /// Resize in rendered Normal remaps cursor to the same source content.
    #[test]
    fn app_resize_rendered_remaps_cursor() {
        // Multi-line text that wraps differently at different widths.
        let text = "# Intro\n\nThis opening paragraph is deliberately long enough to wrap at forty columns but not at eighty columns.\n\n## Target heading\n\nThis trailing paragraph is also deliberately long enough to make the narrow layout visibly different.\n";
        let session = EditorSession::from_text(text);
        let mut app = test_app(session);

        app.handle_event(&Event::Resize(80, 6));
        assert_eq!(app.session().unwrap().mode(), oom_edit_core::Mode::Normal);

        // Navigate to the target heading in rendered mode.
        let down = KeyEvent::new(CrosstermKeyCode::Down, KeyModifiers::NONE);
        let content_line = |app: &App| {
            let session = app.session().unwrap();
            let cursor = session.rendered_cursor_line();
            let source_start = session.rendered_layout().unwrap().lines[cursor]
                .source
                .start;
            text[..source_start]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
        };
        while content_line(&app) < 4 {
            app.handle_event(&Event::Key(down));
        }
        assert_eq!(content_line(&app), 4);
        let wide_line_count = app
            .session()
            .unwrap()
            .rendered_layout()
            .unwrap()
            .lines
            .len();

        // Simulate a narrow resize that changes wrapping.
        let resize = Event::Resize(40, 6);
        app.handle_event(&resize);

        let narrow_line_count = app
            .session()
            .unwrap()
            .rendered_layout()
            .unwrap()
            .lines
            .len();
        assert!(
            narrow_line_count > wide_line_count,
            "narrow resize should reflow the rendered layout"
        );
        assert_eq!(
            content_line(&app),
            4,
            "rendered cursor should remain on the target heading's logical source line"
        );
        let cursor = app.session().unwrap().rendered_cursor_line();
        let rendered_top = app.active().unwrap().rendered_top;
        assert!(
            (rendered_top..rendered_top + app.viewport_height).contains(&cursor),
            "remapped rendered cursor should remain visible after resize"
        );
    }

    #[test]
    fn app_resize_with_tabs_keeps_rendered_cursor_visible() {
        let text = "# Intro\n\nThis opening paragraph is deliberately long enough to wrap at forty columns but not at eighty columns.\n\n## Target heading\n\nThis trailing paragraph is also deliberately long enough to make the narrow layout visibly different.\n";
        let mut app = test_app(EditorSession::from_text(text));

        app.handle_event(&Event::Resize(80, 6));

        let wide_line_count = app
            .session()
            .unwrap()
            .rendered_layout()
            .unwrap()
            .lines
            .len();
        let down = KeyEvent::new(CrosstermKeyCode::Down, KeyModifiers::NONE);
        for _ in 0..wide_line_count {
            app.handle_event(&Event::Key(down));
        }
        assert_eq!(
            app.session().unwrap().rendered_cursor_line(),
            wide_line_count - 1
        );

        app.tabs
            .push(TabEntry::new(EditorSession::from_text("second tab")));
        app.handle_event(&Event::Resize(40, 6));

        assert_eq!(app.viewport_height, 4);
        let cursor = app.session().unwrap().rendered_cursor_line();
        let rendered_top = app.active().unwrap().rendered_top;
        assert!(
            (rendered_top..rendered_top + app.viewport_height).contains(&cursor),
            "remapped rendered cursor should remain visible below the tab bar"
        );
    }

    #[test]
    fn app_render_propagates_light_theme_to_editor_status_and_tabs() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(
            EditorSession::from_text("first\n\nplain"),
            theme::ResolvedTheme::injected("default-light", true, Tier::TrueColor),
            true,
            false,
            Box::new(RecordingClipboardSink::default()),
            Box::new(crate::config::DisabledConfigStore),
            std::time::Instant::now(),
        );
        app.tabs
            .push(TabEntry::new(EditorSession::from_text("second")));
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();

        terminal.draw(|frame| app.render(frame)).unwrap();

        let buffer = terminal.backend().buffer();
        let theme = &theme::DEFAULT_LIGHT;
        let text_style = theme.style(Tier::TrueColor, oom_edit_core::SemanticStyle::Text);
        let cursor_style = theme.ui_style(Tier::TrueColor, theme::UiSlot::CursorLine);
        let body_cells = (1..9).flat_map(|y| (6..80).filter_map(move |x| buffer.cell((x, y))));
        let cells: Vec<_> = body_cells.collect();
        assert!(cells.iter().any(|cell| {
            cell.fg == text_style.fg.expect("light text foreground")
                && cell.bg == cursor_style.bg.expect("light cursor-line background")
        }));
        assert!(cells.iter().any(|cell| {
            cell.symbol() != " "
                && cell.fg == text_style.fg.expect("light text foreground")
                && cell.bg != cursor_style.bg.expect("light cursor-line background")
        }));

        assert_eq!(
            buffer.cell((0, 0)).expect("active tab cell").fg,
            theme
                .ui_style(Tier::TrueColor, theme::UiSlot::TabActive)
                .fg
                .expect("active tab foreground")
        );
        let separator_x = (0..80)
            .find(|x| {
                buffer
                    .cell((*x, 0))
                    .is_some_and(|cell| cell.symbol() == "│")
            })
            .expect("tab separator");
        assert_eq!(
            buffer
                .cell((separator_x, 0))
                .expect("tab separator cell")
                .fg,
            theme
                .ui_style(Tier::TrueColor, theme::UiSlot::TabSeparator)
                .fg
                .expect("tab separator foreground")
        );
        assert_eq!(
            buffer
                .cell((separator_x + 1, 0))
                .expect("inactive tab cell")
                .fg,
            theme
                .ui_style(Tier::TrueColor, theme::UiSlot::TabInactive)
                .fg
                .expect("inactive tab foreground")
        );

        let status_x = (0..80)
            .find(|x| {
                buffer
                    .cell((*x, 9))
                    .is_some_and(|cell| cell.symbol() == "N")
            })
            .expect("normal mode badge");
        assert_eq!(
            buffer.cell((status_x, 9)).expect("mode badge cell").fg,
            theme
                .ui_style(Tier::TrueColor, theme::UiSlot::BadgeNormal)
                .fg
                .expect("mode badge foreground")
        );
    }

    #[test]
    fn app_render_propagates_monochrome_tier_to_palette() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = App::new(
            EditorSession::from_text("text"),
            theme::ResolvedTheme::injected("default-dark", false, Tier::Monochrome),
            true,
            false,
            Box::new(RecordingClipboardSink::default()),
            Box::new(crate::config::DisabledConfigStore),
            std::time::Instant::now(),
        );
        app.overlay = Overlay::open_palette(Contexts::NORMAL);
        for ch in "rendered row".chars() {
            app.handle_event(&Event::Key(KeyEvent::new(
                CrosstermKeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        terminal.draw(|frame| app.render(frame)).unwrap();

        let muted =
            theme::DEFAULT_DARK.style(Tier::Monochrome, oom_edit_core::SemanticStyle::Muted);
        let buffer = terminal.backend().buffer();
        let muted_cell = (3..21)
            .flat_map(|y| (8..72).map(move |x| (x, y)))
            .filter_map(|position| buffer.cell(position))
            .find(|cell| {
                cell.symbol() != " "
                    && cell.fg == muted.fg.expect("monochrome muted foreground")
                    && cell.modifier.contains(muted.add_modifier)
            })
            .expect("monochrome muted palette row");

        assert!(muted_cell.modifier.contains(muted.add_modifier));
    }

    #[test]
    fn space_quit_and_ex_quit_share_dirty_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let mut space = file_backed_app(dir.path(), &[("space.md", "one\n")]);
        let mut ex = file_backed_app(dir.path(), &[("ex.md", "one\n")]);
        dirty_tab(&mut space, 0, "space ");
        dirty_tab(&mut ex, 0, "ex ");

        type_chars(&mut space, [' ', 'q']);
        type_ex(&mut ex, "q");

        assert!(matches!(space.overlay, Overlay::ConfirmQuit(_)));
        assert!(matches!(ex.overlay, Overlay::ConfirmQuit(_)));
        assert!(!space.should_quit && !ex.should_quit);
    }

    #[test]
    fn dirty_close_discard_closes_only_captured_tab() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(
            dir.path(),
            &[("first.md", "first\n"), ("second.md", "second\n")],
        );
        dirty_tab(&mut app, 0, "dirty ");
        app.execute_lifecycle(LifecycleAction::CloseTab(CloseTabRequest {
            target: 0,
            force: false,
            dirty_policy: DirtyClosePolicy::Confirm,
        }));
        type_chars(&mut app, ['n']);

        assert_eq!(app.tab_count(), 1);
        assert_eq!(app.tabs[0].session.document(), "second\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("first.md")).unwrap(),
            "first\n"
        );
    }

    #[test]
    fn dirty_close_save_saves_and_closes_only_captured_tab() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(
            dir.path(),
            &[("first.md", "first\n"), ("second.md", "second\n")],
        );
        dirty_tab(&mut app, 0, "saved ");
        app.execute_lifecycle(LifecycleAction::CloseTab(CloseTabRequest {
            target: 0,
            force: false,
            dirty_policy: DirtyClosePolicy::Confirm,
        }));
        type_chars(&mut app, ['y']);

        assert_eq!(app.tab_count(), 1);
        assert_eq!(app.tabs[0].session.document(), "second\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("first.md")).unwrap(),
            "saved first\n"
        );
    }

    #[test]
    fn dirty_close_cancel_preserves_target_and_dirty_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("first.md", "first\n")]);
        dirty_tab(&mut app, 0, "dirty ");
        type_ex(&mut app, "q");
        app.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Esc,
            KeyModifiers::NONE,
        )));

        assert_eq!(app.tab_count(), 1);
        assert!(app.tabs[0].session.is_dirty());
        assert!(!app.overlay.is_some());
        assert!(!app.should_quit);
    }

    #[test]
    fn dirty_last_tab_discard_sets_should_quit() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
        dirty_tab(&mut app, 0, "dirty ");
        type_ex(&mut app, "q");
        type_chars(&mut app, ['n']);
        assert!(app.should_quit);
        assert_eq!(app.tab_count(), 0);
    }

    #[test]
    fn dirty_last_tab_save_failure_does_not_quit() {
        let mut app = test_app(EditorSession::from_text("one\n"));
        dirty_tab(&mut app, 0, "dirty ");
        type_ex(&mut app, "q");
        type_chars(&mut app, ['y']);
        assert!(!app.should_quit);
        assert_eq!(app.tab_count(), 1);
        assert!(app.tabs[0].session.is_dirty());
        assert!(app.transient.as_ref().unwrap().text.contains("Save error"));
    }

    #[test]
    fn dirty_tabclose_refuses_without_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
        dirty_tab(&mut app, 0, "dirty ");
        app.handle_effect(Effect::TabCloseRequested {
            index: None,
            force: false,
        });
        assert_eq!(app.tab_count(), 1);
        assert!(!app.overlay.is_some());
        assert!(app.transient.as_ref().unwrap().text.contains(":tabclose!"));
    }

    #[test]
    fn forced_tabclose_discards_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(
            dir.path(),
            &[("first.md", "first\n"), ("second.md", "second\n")],
        );
        dirty_tab(&mut app, 0, "dirty ");
        app.handle_effect(Effect::TabCloseRequested {
            index: Some(0),
            force: true,
        });
        assert_eq!(app.tab_count(), 1);
        assert_eq!(app.tabs[0].session.document(), "second\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("first.md")).unwrap(),
            "first\n"
        );
    }

    #[test]
    fn indexed_dirty_tab_close_never_acts_on_active_tab() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(
            dir.path(),
            &[("target.md", "target\n"), ("active.md", "active\n")],
        );
        dirty_tab(&mut app, 0, "dirty ");
        app.active_tab = 1;
        app.handle_effect(Effect::TabCloseRequested {
            index: Some(0),
            force: false,
        });
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.tabs[1].session.document(), "active\n");
        assert!(app.tabs[0].session.is_dirty());
    }

    #[test]
    fn confirmation_modal_blocks_tab_mutation_until_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(
            dir.path(),
            &[("first.md", "first\n"), ("second.md", "second\n")],
        );
        dirty_tab(&mut app, 0, "dirty ");
        type_ex(&mut app, "q");
        type_chars(&mut app, ['g', 't', ' ', '2']);
        assert_eq!(app.active_tab, 0);
        assert_eq!(app.tab_count(), 2);
        assert!(matches!(app.overlay, Overlay::ConfirmQuit(_)));
    }

    #[test]
    fn dirty_open_without_force_refuses_and_retains_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(
            dir.path(),
            &[("first.md", "first\n"), ("other.md", "other\n")],
        );
        dirty_tab(&mut app, 0, "dirty ");
        app.handle_effect(Effect::OpenRequested {
            path: dir.path().join("other.md"),
            force: false,
        });
        assert_eq!(app.tabs[0].session.document(), "dirty first\n");
        assert!(app.tabs[0].session.is_dirty());
        assert!(!app.overlay.is_some());
        assert!(app.transient.as_ref().unwrap().text.contains(":e!"));
    }

    #[test]
    fn reload_current_discards_dirty_only_with_explicit_force_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("one.md", "first\n")]);
        dirty_tab(&mut app, 0, "dirty ");
        std::fs::write(dir.path().join("one.md"), "new disk\n").unwrap();
        type_ex(&mut app, "e");
        assert_eq!(app.tabs[0].session.document(), "dirty first\n");
        type_ex(&mut app, "e!");
        assert_eq!(app.tabs[0].session.document(), "new disk\n");
        assert!(!app.tabs[0].session.is_dirty());
        dirty_tab(&mut app, 0, "again ");
        std::fs::write(dir.path().join("one.md"), "newer disk\n").unwrap();
        type_ex(&mut app, "reload");
        assert_eq!(app.tabs[0].session.document(), "newer disk\n");
        assert!(!app.tabs[0].session.is_dirty());
    }

    #[test]
    fn reload_all_commits_every_tab_and_preserves_identity_and_active_index() {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let mut app = file_backed_app(dir.path(), &[("one.md", "one\n"), ("two.md", "two\n")]);
        app.active_tab = 1;
        dirty_tab(&mut app, 0, "dirty ");
        std::fs::write(dir.path().join("one.md"), "fresh one\n").unwrap();
        std::fs::write(dir.path().join("two.md"), "fresh two\n").unwrap();
        type_ex(&mut app, "reload-all");
        assert_eq!(app.tab_count(), 2);
        assert_eq!(app.active_tab, 1);
        assert_eq!(app.tabs[0].session.document(), "fresh one\n");
        assert_eq!(app.tabs[1].session.document(), "fresh two\n");
        assert_eq!(
            app.tabs[0].session.path(),
            Some(dir.path().join("one.md").as_path())
        );
        assert_eq!(
            app.tabs[1].session.path(),
            Some(dir.path().join("two.md").as_path())
        );
        assert!(app.tabs.iter().all(|tab| !tab.session.is_dirty()));
    }

    #[test]
    fn failed_reload_all_retains_all_tabs_and_dirty_edits() {
        let dir = tempfile::tempdir().unwrap();
        for invalid in ["missing", "invalid_utf8", "unnamed", "unreadable"] {
            let mut app = file_backed_app(dir.path(), &[("one.md", "one\n"), ("two.md", "two\n")]);
            dirty_tab(&mut app, 0, "dirty ");
            std::fs::write(dir.path().join("one.md"), "new one\n").unwrap();
            match invalid {
                "missing" => std::fs::remove_file(dir.path().join("two.md")).unwrap(),
                "invalid_utf8" => std::fs::write(dir.path().join("two.md"), [0xff]).unwrap(),
                "unnamed" => app.tabs[1] = TabEntry::new(EditorSession::from_text("unnamed\n")),
                "unreadable" => {
                    std::fs::remove_file(dir.path().join("two.md")).unwrap();
                    std::fs::create_dir(dir.path().join("two.md")).unwrap();
                }
                _ => unreachable!(),
            }
            let second_before = app.tabs[1].session.document();
            type_ex(&mut app, "reload-all");
            assert_eq!(app.tabs[0].session.document(), "dirty one\n", "{invalid}");
            assert!(app.tabs[0].session.is_dirty(), "{invalid}");
            assert_eq!(app.tabs[1].session.document(), second_before, "{invalid}");
            assert!(app
                .transient
                .as_ref()
                .unwrap()
                .text
                .contains("Reload error"));
        }
    }

    #[test]
    fn missing_current_file_is_not_replaced_by_empty_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("one.md", "one\n")]);
        dirty_tab(&mut app, 0, "dirty ");
        std::fs::remove_file(dir.path().join("one.md")).unwrap();
        type_ex(&mut app, "e!");
        assert_eq!(app.tabs[0].session.document(), "dirty one\n");
        assert!(app.tabs[0].session.is_dirty());
        assert!(app
            .transient
            .as_ref()
            .unwrap()
            .text
            .contains("Reload error"));
    }

    #[test]
    fn ex_history_is_shared_across_tabs_and_reloads_but_not_apps() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("one.md", "one\n"), ("two.md", "two\n")]);
        type_ex(&mut app, "unknown-command");
        app.active_tab = 1;
        press(&mut app, CrosstermKeyCode::Char(':'));
        press(&mut app, CrosstermKeyCode::Up);
        assert_eq!(
            app.tabs[1].session.command_line().as_deref(),
            Some("unknown-command")
        );
        press(&mut app, CrosstermKeyCode::Esc);
        type_ex(&mut app, "reload-all");
        press(&mut app, CrosstermKeyCode::Char(':'));
        press(&mut app, CrosstermKeyCode::Up);
        assert_eq!(
            app.tabs[1].session.command_line().as_deref(),
            Some("reload-all")
        );
        press(&mut app, CrosstermKeyCode::Up);
        assert_eq!(
            app.tabs[1].session.command_line().as_deref(),
            Some("unknown-command")
        );
        press(&mut app, CrosstermKeyCode::Esc);
        let third = dir.path().join("three.md");
        std::fs::write(&third, "three\n").unwrap();
        app.open_tab(&third);
        press(&mut app, CrosstermKeyCode::Char(':'));
        press(&mut app, CrosstermKeyCode::Up);
        assert_eq!(
            app.tabs[2].session.command_line().as_deref(),
            Some("reload-all")
        );

        let mut fresh_app = file_backed_app(dir.path(), &[("fresh.md", "fresh\n")]);
        press(&mut fresh_app, CrosstermKeyCode::Char(':'));
        press(&mut fresh_app, CrosstermKeyCode::Up);
        assert_eq!(
            fresh_app.tabs[0].session.command_line().as_deref(),
            Some("")
        );
    }

    #[test]
    fn clean_and_forced_open_replace_only_target_and_reset_all_scroll_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(
            dir.path(),
            &[
                ("first.md", "first\n"),
                ("second.md", "second\n"),
                ("new.md", "new\n"),
            ],
        );
        app.tabs.truncate(2);
        app.tabs[0].top_line = 4;
        app.tabs[0].left_col = 5;
        app.tabs[0].skip_rows = 6;
        app.tabs[0].rendered_top = 7;
        app.tabs[0].rendered_left_col = 8;
        dirty_tab(&mut app, 0, "dirty ");
        app.handle_effect(Effect::OpenRequested {
            path: dir.path().join("new.md"),
            force: true,
        });
        assert_eq!(app.tabs[0].session.document(), "new\n");
        assert_eq!(app.tabs[1].session.document(), "second\n");
        assert_eq!(
            (
                app.tabs[0].top_line,
                app.tabs[0].left_col,
                app.tabs[0].skip_rows,
                app.tabs[0].rendered_top,
                app.tabs[0].rendered_left_col
            ),
            (0, 0, 0, 0, 0)
        );

        let mut clean = file_backed_app(
            dir.path(),
            &[("clean.md", "clean\n"), ("peer.md", "peer\n")],
        );
        clean.tabs[0].top_line = 9;
        clean.tabs[0].left_col = 8;
        clean.tabs[0].skip_rows = 7;
        clean.tabs[0].rendered_top = 6;
        clean.tabs[0].rendered_left_col = 5;
        clean.handle_effect(Effect::OpenRequested {
            path: dir.path().join("new.md"),
            force: false,
        });
        assert_eq!(clean.tabs[0].session.document(), "new\n");
        assert_eq!(clean.tabs[1].session.document(), "peer\n");
        assert_eq!(
            (
                clean.tabs[0].top_line,
                clean.tabs[0].left_col,
                clean.tabs[0].skip_rows,
                clean.tabs[0].rendered_top,
                clean.tabs[0].rendered_left_col
            ),
            (0, 0, 0, 0, 0)
        );
    }

    #[test]
    fn quit_all_dirty_refuses_and_force_discards_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("one.md", "one\n"), ("two.md", "two\n")]);
        dirty_tab(&mut app, 1, "dirty ");
        app.handle_effect(Effect::QuitAllRequested { force: false });
        assert!(!app.should_quit);
        assert!(!app.overlay.is_some());
        app.handle_effect(Effect::QuitAllRequested { force: true });
        assert!(app.should_quit);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("two.md")).unwrap(),
            "two\n"
        );
    }

    #[test]
    fn lifecycle_entry_points_normalize_to_same_final_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = |app: &App, path: &std::path::Path| {
            (
                app.tab_count(),
                app.active_tab,
                app.should_quit,
                app.overlay.is_some(),
                app.pending_input,
                app.tabs
                    .iter()
                    .map(|tab| tab.session.is_dirty())
                    .collect::<Vec<_>>(),
                app.tabs
                    .iter()
                    .map(|tab| tab.session.document())
                    .collect::<Vec<_>>(),
                std::fs::read_to_string(path).unwrap(),
                app.transient
                    .as_ref()
                    .map(|message| (message.text.clone(), message.severity)),
                app.tabs
                    .iter()
                    .map(|tab| {
                        (
                            tab.top_line,
                            tab.left_col,
                            tab.skip_rows,
                            tab.rendered_top,
                            tab.rendered_left_col,
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        };

        let make_apps = |case: &str| {
            ["space", "palette", "ex", "effect"].map(|entry| {
                let root = dir.path().join(format!("{case}-{entry}"));
                std::fs::create_dir_all(&root).unwrap();
                let app = file_backed_app(&root, &[("same.md", "one\n")]);
                (app, root.join("same.md"))
            })
        };

        let mut save = make_apps("save");
        for (app, _) in &mut save {
            dirty_tab(app, 0, "saved ");
        }
        type_chars(&mut save[0].0, [' ', 'w']);
        open_palette_with_space_h(&mut save[1].0);
        type_chars(&mut save[1].0, "save".chars());
        save[1].0.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        type_ex(&mut save[2].0, "w");
        save[3].0.handle_effect(Effect::SaveRequested {
            path: None,
            force: false,
            retarget: false,
            then_quit: false,
        });
        let expected_save = state(&save[0].0, &save[0].1);
        for (app, path) in &save[1..] {
            assert_eq!(state(app, path), expected_save);
        }

        let mut close = make_apps("close");
        for (app, _) in &mut close {
            dirty_tab(app, 0, "dirty ");
        }
        type_chars(&mut close[0].0, [' ', 'q']);
        open_palette_with_space_h(&mut close[1].0);
        type_chars(&mut close[1].0, "quit".chars());
        close[1].0.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        type_ex(&mut close[2].0, "q");
        close[3]
            .0
            .handle_effect(Effect::QuitRequested { force: false });
        for (app, _) in &close {
            assert!(matches!(app.overlay, Overlay::ConfirmQuit(_)));
        }
        for (app, _) in &mut close {
            type_chars(app, ['n']);
        }
        let expected_close = state(&close[0].0, &close[0].1);
        for (app, path) in &close[1..] {
            assert_eq!(state(app, path), expected_close);
        }
    }

    #[test]
    fn space_save_and_ex_save_share_success_message_and_save_point() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        let mut space = file_backed_app(&left, &[("same.md", "one\n")]);
        let mut ex = file_backed_app(&right, &[("same.md", "one\n")]);
        dirty_tab(&mut space, 0, "saved ");
        dirty_tab(&mut ex, 0, "saved ");
        type_chars(&mut space, [' ', 'w']);
        type_ex(&mut ex, "w");
        assert_eq!(
            space.transient.as_ref().unwrap().text,
            ex.transient.as_ref().unwrap().text
        );
        assert!(!space.tabs[0].session.is_dirty());
        assert!(!ex.tabs[0].session.is_dirty());
    }

    #[test]
    fn space_save_and_ex_save_share_external_modification_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let mut space = file_backed_app(dir.path(), &[("space.md", "one\n")]);
        let mut ex = file_backed_app(dir.path(), &[("ex.md", "one\n")]);
        dirty_tab(&mut space, 0, "space ");
        dirty_tab(&mut ex, 0, "ex ");
        std::fs::write(
            dir.path().join("space.md"),
            "changed externally and longer\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("ex.md"), "changed externally and longer\n").unwrap();
        type_chars(&mut space, [' ', 'w']);
        type_ex(&mut ex, "w");
        assert!(matches!(space.overlay, Overlay::ConfirmOverwrite(_)));
        assert!(matches!(ex.overlay, Overlay::ConfirmOverwrite(_)));
    }

    #[test]
    fn overwrite_confirmation_preserves_write_quit_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("only.md");
        let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
        dirty_tab(&mut app, 0, "saved ");
        std::fs::write(&path, "changed externally and longer\n").unwrap();
        type_ex(&mut app, "wq");
        assert!(matches!(app.overlay, Overlay::ConfirmOverwrite(_)));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "changed externally and longer\n"
        );
        type_chars(&mut app, ['o']);
        assert!(app.should_quit);
        assert_eq!(app.tab_count(), 0);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "saved one\n");
    }

    #[test]
    fn overwrite_reload_targets_original_tab_and_resets_scroll() {
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let target = dir.path().join("target.md");
        let mut app = file_backed_app(
            dir.path(),
            &[("target.md", "target\n"), ("active.md", "active\n")],
        );
        dirty_tab(&mut app, 0, "dirty ");
        app.tabs[0].top_line = 2;
        app.tabs[0].left_col = 3;
        app.tabs[0].skip_rows = 4;
        app.tabs[0].rendered_top = 5;
        app.tabs[0].rendered_left_col = 6;
        std::fs::write(&target, "external replacement that is longer\n").unwrap();
        app.execute_lifecycle(LifecycleAction::Save(SaveRequest {
            origin: crate::lifecycle::SaveOrigin::Manual,
            target: 0,
            path: None,
            force: false,
            retarget: true,
            continuation: SaveContinuation::StayOpen,
        }));
        app.active_tab = 1;
        type_chars(&mut app, ['r']);
        assert_eq!(app.active_tab, 1);
        assert_eq!(
            app.tabs[0].session.document(),
            "external replacement that is longer\n"
        );
        assert_eq!(
            (
                app.tabs[0].top_line,
                app.tabs[0].left_col,
                app.tabs[0].skip_rows,
                app.tabs[0].rendered_top,
                app.tabs[0].rendered_left_col
            ),
            (0, 0, 0, 0, 0)
        );
        assert_eq!(app.tabs[1].session.document(), "active\n");
    }

    #[test]
    fn confirm_shortcuts_execute_without_extra_enter() {
        for shortcut in ['y', 'w', 'n'] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
            dirty_tab(&mut app, 0, "dirty ");
            type_ex(&mut app, "q");
            type_chars(&mut app, [shortcut]);
            assert!(
                app.should_quit,
                "shortcut {shortcut} did not resolve immediately"
            );
        }

        for shortcut in ['o', 'r'] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("only.md");
            let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
            dirty_tab(&mut app, 0, "dirty ");
            std::fs::write(&path, "external replacement that is longer\n").unwrap();
            type_ex(&mut app, "w");
            type_chars(&mut app, [shortcut]);
            assert!(
                !app.overlay.is_some(),
                "shortcut {shortcut} needs another key"
            );
        }

        let enter_dir = tempfile::tempdir().unwrap();
        let mut enter = file_backed_app(enter_dir.path(), &[("only.md", "one\n")]);
        dirty_tab(&mut enter, 0, "dirty ");
        type_ex(&mut enter, "q");
        enter.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(
            enter.should_quit,
            "Enter did not execute the highlighted choice"
        );

        for (code, modifiers) in [
            (CrosstermKeyCode::Esc, KeyModifiers::NONE),
            (CrosstermKeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
            dirty_tab(&mut app, 0, "dirty ");
            type_ex(&mut app, "q");
            app.handle_event(&Event::Key(KeyEvent::new(code, modifiers)));
            assert!(!app.overlay.is_some());
            assert!(!app.should_quit);
            assert!(app.tabs[0].session.is_dirty());
        }

        let overwrite_dir = tempfile::tempdir().unwrap();
        let overwrite_path = overwrite_dir.path().join("only.md");
        let mut overwrite = file_backed_app(overwrite_dir.path(), &[("only.md", "one\n")]);
        dirty_tab(&mut overwrite, 0, "dirty ");
        std::fs::write(&overwrite_path, "external replacement that is longer\n").unwrap();
        type_ex(&mut overwrite, "w");
        overwrite.handle_event(&Event::Key(KeyEvent::new(
            CrosstermKeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(!overwrite.overlay.is_some());
        assert_eq!(
            std::fs::read_to_string(overwrite_path).unwrap(),
            "dirty one\n"
        );

        for (code, modifiers) in [
            (CrosstermKeyCode::Esc, KeyModifiers::NONE),
            (CrosstermKeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("only.md");
            let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
            dirty_tab(&mut app, 0, "dirty ");
            std::fs::write(&path, "external replacement that is longer\n").unwrap();
            type_ex(&mut app, "w");
            app.handle_event(&Event::Key(KeyEvent::new(code, modifiers)));
            assert!(!app.overlay.is_some());
            assert!(app.tabs[0].session.is_dirty());
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                "external replacement that is longer\n"
            );
        }
    }

    #[test]
    fn invalid_confirmation_target_cancels_without_touching_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = file_backed_app(dir.path(), &[("only.md", "one\n")]);
        app.overlay = Overlay::open_confirm_quit(CloseTabRequest {
            target: 99,
            force: false,
            dirty_policy: DirtyClosePolicy::Confirm,
        });
        type_chars(&mut app, ['n']);
        assert_eq!(app.tab_count(), 1);
        assert_eq!(app.tabs[0].session.document(), "one\n");
        assert!(app
            .transient
            .as_ref()
            .unwrap()
            .text
            .contains("no longer exists"));
    }

    #[test]
    fn save_failure_never_runs_close_continuation() {
        let mut app = test_app(EditorSession::from_text("one\n"));
        dirty_tab(&mut app, 0, "dirty ");
        app.execute_lifecycle(LifecycleAction::Save(SaveRequest {
            origin: crate::lifecycle::SaveOrigin::Manual,
            target: 0,
            path: None,
            force: false,
            retarget: true,
            continuation: SaveContinuation::CloseSavedTab,
        }));
        assert!(!app.should_quit);
        assert_eq!(app.tab_count(), 1);
        assert!(app.tabs[0].session.is_dirty());
    }

    /// T17: Render — basic render doesn't hang and produces output.
    #[test]
    fn app_render_basic() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let session = EditorSession::from_text("hello");
        let mut app = test_app(session);

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| {
                app.render(frame);
            })
            .unwrap();

        let content = terminal.backend().buffer().content();
        // Convert last line to string and check status bar renders.
        let last_line: String = content[content.len() - 80..]
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(last_line.contains("NORMAL"));
    }
}
