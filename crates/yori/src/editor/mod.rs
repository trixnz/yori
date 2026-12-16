//! Native aligned editor: viewport rendering, syntax, selection, and input.

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    path::PathBuf,
    rc::Rc,
};

mod change_navigation;
mod chrome;
mod completion;
mod connections;
mod find;
mod footer;
mod highlighting;
mod input;
mod merge;
mod persistence;
mod restoration;
mod scrollbar;
mod vim;
mod whitespace;
mod wrapping;

use crate::appearance;
use yori_document::editing::{EditHistory, EditOutcome, Motion};

use gpui_kit::component::{
    ActiveTheme, ElementExt,
    highlighter::SyntaxHighlighter,
    input::{Rope, RopeExt},
};
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, FocusHandle,
    Focusable, Font, HighlightStyle, InteractiveElement, IntoElement, KeyBinding, MouseButton,
    MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Render, ScrollDelta, ScrollEvent,
    SharedString, Styled, StyledText, TestSupportExt, TextRun, UTF16Selection, Window, canvas,
    container_query, div, point, px,
};
use yori::{
    display::{DisplayLine, max_display_columns, source_offset_at},
    document_info::{Language, LineEndings},
    geometry::{EditorGeometry, LocalHit, display_units, horizontal_scroll_limit, whole_rows},
    navigation::ChangeNavigation,
};
use yori_diff::{Alignment, DiffKind, IntralineDiff};
use yori_document::Document;

const FOOTER_HEIGHT: f32 = 32.0;
const HEADER_HEIGHT: f32 = 64.0;
const LINE_HEIGHT: f32 = 22.0;
const RESTORE_WIDTH: f32 = 26.0;
const TEXT_INSET: f32 = 8.0;
// Include the fixed inset in the gutter so shaping, caret and hit testing share one text origin.
const GUTTER_WIDTH: f32 = 64.0 + RESTORE_WIDTH + TEXT_INSET;
const TAB_WIDTH: usize = 4;
const OVERSCAN_ROWS: usize = 4;
pub(crate) const KEY_CONTEXT: &str = "AlignedEditor";

gpui_kit::actions!(
    aligned_editor,
    [
        CopySelected,
        CutSelected,
        Paste,
        RestoreSelectedLines,
        SelectAll,
        Undo,
        Redo,
        Backspace,
        Delete,
        Newline,
        InsertTab,
        MoveLeft,
        MoveRight,
        MoveUp,
        MoveDown,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        MoveHome,
        MoveEnd,
        SelectHome,
        SelectEnd,
        MoveStart,
        MoveFinish,
        PreviousChange,
        NextChange,
        FocusPreviousPane,
        FocusNextPane,
        ToggleWordWrap,
        OpenFind,
        FindNext,
        FindPrevious,
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Left,
    Right,
    Incoming,
}

impl Side {
    fn from_hit(hit: &LocalHit) -> Self {
        if hit.left_side {
            Self::Left
        } else if hit.incoming_side {
            Self::Incoming
        } else {
            Self::Right
        }
    }

    fn pane_width(self, geometry: EditorGeometry) -> f32 {
        match self {
            Self::Left => geometry.pane_width(),
            Self::Right => geometry.right_pane_width(),
            Self::Incoming => geometry.incoming_pane_width(),
        }
    }

    fn text_width(self, geometry: EditorGeometry) -> f32 {
        geometry.text_width(self.pane_width(geometry))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneFocusBoundary {
    Previous,
    Next,
}

#[derive(Clone, Copy)]
enum HitX {
    Caret(f32),
    Glyph(f32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectionUnit {
    Caret,
    Word,
    Line,
}

impl SelectionUnit {
    fn for_click(event: &MouseDownEvent, hit: &LocalHit) -> Self {
        if event.modifiers.shift {
            return Self::Caret;
        }

        match event.click_count {
            2 if !hit.in_gutter => Self::Word,
            3 => Self::Line,
            _ => Self::Caret,
        }
    }
}

struct SelectionDrag {
    unit: SelectionUnit,
    origin: Range<usize>,
}

impl SelectionDrag {
    fn caret(anchor: usize) -> Self {
        Self {
            unit: SelectionUnit::Caret,
            origin: anchor..anchor,
        }
    }
}

#[derive(Clone, Debug)]
struct Selection {
    side: Side,
    anchor: usize,
    head: usize,
}

fn word_at(text: &str, offset: usize) -> Option<Range<usize>> {
    yori_document::token_ranges(text).find(|range| range.contains(&offset))
}

impl Selection {
    fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VisualAffinity {
    projection: u64,
    side: Side,
    offset: usize,
    logical_row: usize,
    continuation: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SourceLocation {
    glyph_offset: Option<usize>,
    projection: u64,
    side: Side,
    offset: usize,
    logical_row: usize,
    continuation: usize,
}

impl SourceLocation {
    fn affinity(self) -> VisualAffinity {
        VisualAffinity {
            projection: self.projection,
            side: self.side,
            offset: self.offset,
            logical_row: self.logical_row,
            continuation: self.continuation,
        }
    }
}

#[derive(Clone, Copy)]
struct RowHighlighting<'a> {
    syntax: &'a highlighting::VisibleSyntax,
    intraline: &'a IntralineDiff,
}

pub(super) struct PaneDocument {
    path: PathBuf,
    editable: bool,
    saveable: bool,
    max_display_columns: usize,
    document: Document,
    highlighter: Option<SyntaxHighlighter>,
    highlight_generation: u64,
    syntax_cache: RefCell<highlighting::SyntaxCache>,
    language_override: Option<Language>,
    line_endings: LineEndings,
}

impl PaneDocument {
    pub(super) fn new(path: PathBuf, document: Document) -> Self {
        let max_display_columns = max_display_columns(&document, TAB_WIDTH);
        let line_endings = LineEndings::from_document(&document);

        Self {
            path,
            editable: false,
            saveable: false,
            max_display_columns,
            document,
            highlighter: None,
            highlight_generation: 0,
            syntax_cache: RefCell::default(),
            language_override: None,
            line_endings,
        }
    }

    #[cfg(test)]
    fn new_highlighted(path: PathBuf, document: Document) -> Self {
        let mut pane = Self::new(path, document);
        pane.highlighter = pane
            .language()
            .grammar()
            .map(|grammar| Self::highlighter_for(grammar, pane.document.text()));

        pane
    }

    fn language(&self) -> Language {
        self.language_override
            .unwrap_or_else(|| Language::detect(&self.path))
    }

    fn highlighter_for(grammar: &str, text: &str) -> SyntaxHighlighter {
        let mut highlighter = SyntaxHighlighter::new(grammar);
        highlighter.update(None, &Rope::from(text), None);

        highlighter
    }

    fn change_language(&mut self, language: Option<Language>) -> bool {
        let previous = self.language();
        self.language_override = language;
        if self.language() == previous {
            return false;
        }

        self.highlighter = None;
        self.syntax_cache.get_mut().clear();

        true
    }

    #[cfg(test)]
    fn set_language(&mut self, language: Option<Language>) {
        if self.change_language(language)
            && let Some(grammar) = self.language().grammar()
        {
            self.highlighter = Some(Self::highlighter_for(grammar, self.document.text()));
        }
    }

    fn refresh_after_edit(&mut self, edit: &EditOutcome) {
        self.max_display_columns = max_display_columns(&self.document, TAB_WIDTH);
        self.syntax_cache.get_mut().clear();
        self.line_endings = LineEndings::from_document(&self.document);

        if let Some(highlighter) = &mut self.highlighter {
            let new_end = edit.replaced.start + edit.inserted_len;
            let inserted = &self.document.text()[edit.replaced.start..new_end];
            let mut next = highlighter.text().clone();
            next.replace(edit.replaced.clone(), inserted);

            let position = |rope: &Rope, offset| {
                let point = rope.offset_to_point(offset);
                tree_sitter::Point::new(point.row, point.column)
            };
            let change = tree_sitter::InputEdit {
                start_byte: edit.replaced.start,
                old_end_byte: edit.replaced.end,
                new_end_byte: new_end,
                start_position: position(highlighter.text(), edit.replaced.start),
                old_end_position: position(highlighter.text(), edit.replaced.end),
                new_end_position: position(&next, new_end),
            };

            highlighter.update(Some(change), &next, None);
        }
    }
}

pub(super) struct DirtyChanged;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WordWrapChanged {
    pub enabled: bool,
}

struct DirtyState {
    original: String,
    modified: bool,
    saved_resolutions: Vec<bool>,
    saved_to_disk: bool,
}

impl DirtyState {
    fn new(text: &str) -> Self {
        Self {
            original: text.to_owned(),
            modified: false,
            saved_resolutions: Vec::new(),
            saved_to_disk: true,
        }
    }

    fn update(&mut self, text: &str) -> bool {
        let modified = text != self.original;
        let changed = modified != self.modified;
        self.modified = modified;

        changed
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VimKeybindings {
    Disabled,
    Enabled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WordWrap {
    #[default]
    Disabled,
    Enabled,
}

impl WordWrap {
    pub(crate) fn enabled(self) -> bool {
        self == Self::Enabled
    }
}

impl From<bool> for WordWrap {
    fn from(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum HorizontalScrollbarVisibility {
    #[default]
    Hidden,
    Visible,
}

impl HorizontalScrollbarVisibility {
    fn height(self) -> f32 {
        match self {
            Self::Hidden => 0.0,
            Self::Visible => scrollbar::HEIGHT,
        }
    }

    fn is_visible(self) -> bool {
        self == Self::Visible
    }
}

impl From<bool> for VimKeybindings {
    fn from(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

#[derive(Clone, Copy)]
enum EditorActivation {
    Focus,
    Preserve,
}

#[derive(Clone, Copy)]
enum InitialChange {
    First,
    Neutral,
}

#[derive(Clone, Copy)]
struct DiffOptions {
    editable: bool,
    saveable: bool,
    activation: EditorActivation,
    initial_change: InitialChange,
}

pub(super) struct AlignedEditor {
    left: PaneDocument,
    right: PaneDocument,
    alignment: Alignment,
    navigation: ChangeNavigation,
    history: EditHistory,
    merge: Option<merge::MergeState>,
    vim: yori::vim::Vim,
    vim_keybindings: VimKeybindings,
    dirty: DirtyState,
    saving: bool,
    preferred_column: Option<usize>,
    preferred_visual_x: Option<f32>,
    visual_affinity: Option<VisualAffinity>,
    focus: FocusHandle,
    selection: Option<Selection>,
    selection_drag: Option<SelectionDrag>,
    vertical_scroll: f32,
    horizontal_scroll: f32,
    pending_initial_change_row: Option<usize>,
    show_whitespace: bool,
    show_connections: bool,
    word_wrap: WordWrap,
    wrap_projection_cache: wrapping::ProjectionCache,
    hovered_connection: Option<Range<usize>>,
    scrollbar_grab: Option<f32>,
    horizontal_scrollbar_grab: Option<f32>,
    horizontal_scrollbar_visibility: HorizontalScrollbarVisibility,
    find: Option<find::FindBar>,
    // Mouse events are window-local; measured bounds provide the editor's content-local inset.
    content_bounds: Rc<Cell<Bounds<Pixels>>>,
    divider_ratios: Option<[f32; 2]>,
}

impl AlignedEditor {
    #[cfg(test)]
    pub(super) fn new(
        left: PaneDocument,
        right: PaneDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_diff(left, right, true, true, window, cx)
    }

    pub(super) fn new_diff(
        left: PaneDocument,
        right: PaneDocument,
        editable: bool,
        saveable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_diff_with_activation(left, right, editable, saveable, true, window, cx)
    }

    pub(super) fn new_review_diff(
        left: PaneDocument,
        right: PaneDocument,
        editable: bool,
        saveable: bool,
        word_wrap: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut editor =
            Self::new_diff_with_activation(left, right, editable, saveable, false, window, cx);
        editor.word_wrap = word_wrap.into();

        editor
    }

    pub(super) fn new_merge_base(
        left: PaneDocument,
        right: PaneDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_diff_with_options(
            left,
            right,
            DiffOptions {
                editable: true,
                saveable: true,
                activation: EditorActivation::Focus,
                initial_change: InitialChange::Neutral,
            },
            window,
            cx,
        )
    }

    fn new_diff_with_activation(
        left: PaneDocument,
        right: PaneDocument,
        editable: bool,
        saveable: bool,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_diff_with_options(
            left,
            right,
            DiffOptions {
                editable,
                saveable,
                activation: if activate {
                    EditorActivation::Focus
                } else {
                    EditorActivation::Preserve
                },
                initial_change: InitialChange::First,
            },
            window,
            cx,
        )
    }

    fn new_diff_with_options(
        mut left: PaneDocument,
        mut right: PaneDocument,
        options: DiffOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        left.editable = false;
        left.saveable = false;
        right.editable = options.editable;
        right.saveable = options.editable && options.saveable;

        let alignment = Alignment::between(&left.document, &right.document);
        let dirty = DirtyState::new(right.document.text());
        let config = crate::config::editor(cx);

        let focus = cx.focus_handle();
        if matches!(options.activation, EditorActivation::Focus) {
            focus.focus(window, cx);
        }
        cx.on_blur(&focus, window, |this, _, cx| {
            this.selection_drag = None;
            this.cancel_vim();
            cx.notify();
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.selection_drag = None;
                this.scrollbar_grab = None;
                this.horizontal_scrollbar_grab = None;
                this.hovered_connection = None;
                this.cancel_vim();
                cx.notify();
            }
        })
        .detach();
        cx.observe_global::<crate::config::Configuration>(|this, cx| {
            let config = crate::config::editor(cx);
            if VimKeybindings::from(config.vim_keybindings) != this.vim_keybindings {
                this.cancel_vim();
                this.vim_keybindings = config.vim_keybindings.into();
                if config.vim_keybindings && this.selection.is_none() {
                    this.set_selection(Selection {
                        side: Side::Right,
                        anchor: 0,
                        head: 0,
                    });
                }
            }
            if this.show_whitespace && !config.show_whitespace {
                this.horizontal_scroll = 0.0;
            }

            this.show_whitespace = config.show_whitespace;
            this.show_connections = config.show_change_connections;
            this.hovered_connection = None;
            cx.notify();
        })
        .detach();

        let mut editor = Self {
            left,
            right,
            alignment,
            navigation: ChangeNavigation::default(),
            history: EditHistory::default(),
            merge: None,
            vim: yori::vim::Vim::default(),
            vim_keybindings: config.vim_keybindings.into(),
            dirty,
            saving: false,
            preferred_column: None,
            preferred_visual_x: None,
            visual_affinity: None,
            focus,
            selection: None,
            selection_drag: None,
            vertical_scroll: 0.0,
            horizontal_scroll: 0.0,
            pending_initial_change_row: None,
            show_whitespace: config.show_whitespace,
            show_connections: config.show_change_connections,
            word_wrap: config.word_wrap.into(),
            wrap_projection_cache: wrapping::ProjectionCache::default(),
            hovered_connection: None,
            scrollbar_grab: None,
            horizontal_scrollbar_grab: None,
            horizontal_scrollbar_visibility: HorizontalScrollbarVisibility::Hidden,
            find: None,
            divider_ratios: None,
            content_bounds: Rc::new(Cell::new(Bounds::new(
                point(px(0.0), px(0.0)),
                window.viewport_size(),
            ))),
        };
        if matches!(options.initial_change, InitialChange::First) {
            editor.initialize_change_navigation(window, cx);
        }
        editor.schedule_highlighting(Side::Left, window, cx);
        editor.schedule_highlighting(Side::Right, window, cx);

        editor
    }

    fn schedule_highlighting(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.document_mut(side);
        pane.highlight_generation = pane.highlight_generation.wrapping_add(1);
        pane.highlighter = None;
        pane.syntax_cache.get_mut().clear();

        let generation = pane.highlight_generation;
        let language = pane.language();
        let Some(grammar) = language.grammar() else {
            return;
        };

        let text = pane.document.text().to_owned();
        let build = cx.background_executor().spawn(async move {
            let highlighter = PaneDocument::highlighter_for(grammar, &text);

            (text, highlighter)
        });

        cx.spawn_in(window, async move |editor, cx| {
            let (text, highlighter) = build.await;
            let _ = editor.update_in(cx, |editor, _, cx| {
                let pane = editor.document_mut(side);
                if pane.highlight_generation != generation
                    || pane.language() != language
                    || pane.document.text() != text
                {
                    return;
                }

                pane.highlighter = Some(highlighter);
                pane.syntax_cache.get_mut().clear();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn can_edit(&self) -> bool {
        self.right.editable
    }

    pub(super) fn can_save(&self) -> bool {
        self.right.saveable
    }

    #[cfg(test)]
    pub(crate) fn highlighting_ready(&self) -> bool {
        let ready =
            |pane: &PaneDocument| pane.highlighter.is_some() || pane.language().grammar().is_none();

        ready(&self.left) && ready(&self.right)
    }

    #[cfg(test)]
    pub(crate) fn word_wrap_enabled(&self) -> bool {
        self.word_wrap.enabled()
    }

    #[cfg(test)]
    pub(crate) fn applied_preferences(&self) -> crate::config::EditorConfig {
        crate::config::EditorConfig {
            vim_keybindings: self.vim_keybindings == VimKeybindings::Enabled,
            show_whitespace: self.show_whitespace,
            show_change_connections: self.show_connections,
            word_wrap: self.word_wrap.enabled(),
        }
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.dirty.modified
            || self.merge.as_ref().is_some_and(|merge| {
                merge
                    .session
                    .conflicts()
                    .iter()
                    .enumerate()
                    .any(|(index, conflict)| {
                        merge
                            .session
                            .state(conflict.id)
                            .is_some_and(|state| state.resolved)
                            != self
                                .dirty
                                .saved_resolutions
                                .get(index)
                                .copied()
                                .unwrap_or(false)
                    })
            })
    }

    pub(super) fn set_word_wrap(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.word_wrap.enabled() == enabled {
            return;
        }

        self.word_wrap = enabled.into();
        self.invalidate_wrap_projection();
        self.horizontal_scroll = 0.0;
        self.horizontal_scrollbar_grab = None;
        self.horizontal_scrollbar_visibility = HorizontalScrollbarVisibility::Hidden;
        cx.notify();
    }

    fn toggle_word_wrap(&mut self, _: &ToggleWordWrap, _: &mut Window, cx: &mut Context<Self>) {
        let enabled = !self.word_wrap.enabled();
        self.set_word_wrap(enabled, cx);
        cx.emit(WordWrapChanged { enabled });
    }

    pub(super) fn deactivate(&mut self, cx: &mut Context<Self>) {
        self.scrollbar_grab = None;
        self.horizontal_scrollbar_grab = None;
        self.hovered_connection = None;
        self.cancel_vim();
        self.finish_composition();
        cx.notify();
    }

    pub(crate) fn focus_leftmost_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(Side::Left, window, cx);
    }

    fn active_side(&self) -> Side {
        self.selection
            .as_ref()
            .map_or(Side::Right, |selection| selection.side)
    }

    fn focus_previous_pane(
        &mut self,
        _: &FocusPreviousPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = match self.active_side() {
            Side::Left => {
                cx.emit(PaneFocusBoundary::Previous);
                return;
            }
            Side::Right => Side::Left,
            Side::Incoming => Side::Right,
        };

        self.focus_pane(target, window, cx);
    }

    fn focus_next_pane(&mut self, _: &FocusNextPane, window: &mut Window, cx: &mut Context<Self>) {
        let target = match self.active_side() {
            Side::Left => Side::Right,
            Side::Right if self.merge.is_some() => Side::Incoming,
            Side::Right | Side::Incoming => {
                cx.emit(PaneFocusBoundary::Next);
                return;
            }
        };

        self.focus_pane(target, window, cx);
    }

    fn focus_pane(&mut self, target: Side, window: &mut Window, cx: &mut Context<Self>) {
        let projection = self.wrap_projection(window, cx);
        let current = self.active_side();
        let (row, x) = self.selection.as_ref().map_or((0, 0.0), |selection| {
            self.source_position_in(current, selection.head, &projection, window, cx)
        });
        let location =
            self.source_location_for_x_in(target, row, HitX::Caret(x), &projection, window, cx);

        self.cancel_vim();
        self.finish_composition();
        self.preferred_column = None;
        self.preferred_visual_x = None;
        self.visual_affinity = Some(location.affinity());
        self.set_selection(Selection {
            side: target,
            anchor: location.offset,
            head: location.offset,
        });
        self.sync_vim_selection(cx);
        self.reveal_cursor(window, cx);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn document(&self, side: Side) -> &PaneDocument {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
            Side::Incoming => {
                &self
                    .merge
                    .as_ref()
                    .expect("incoming pane requires merge mode")
                    .incoming
            }
        }
    }

    fn document_mut(&mut self, side: Side) -> &mut PaneDocument {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
            Side::Incoming => {
                &mut self
                    .merge
                    .as_mut()
                    .expect("incoming pane requires merge mode")
                    .incoming
            }
        }
    }

    fn line_for_row(&self, side: Side, row: usize) -> Option<usize> {
        if side == Side::Incoming {
            return self
                .merge
                .as_ref()?
                .display
                .rows()
                .get(row)?
                .sources
                .incoming;
        }

        self.alignment.rows().get(row).and_then(|row| {
            if side == Side::Left {
                row.left
            } else {
                row.right
            }
        })
    }

    fn pane_left(&self, side: Side) -> f32 {
        match side {
            Side::Left => 0.0,
            Side::Right => self.geometry().right_pane_left(),
            Side::Incoming => self.geometry().incoming_pane_left(),
        }
    }

    fn row_for_source(&self, side: Side, offset: usize) -> usize {
        if side != Side::Incoming {
            return self.alignment.row_for_offset(
                &self.document(side).document,
                offset,
                side == Side::Left,
            );
        }

        let document = &self.document(side).document;
        let line = document.line_at_offset(offset);
        self.merge
            .as_ref()
            .expect("incoming pane")
            .display
            .rows()
            .iter()
            .position(|row| row.sources.incoming == Some(line))
            .unwrap_or(self.alignment.rows().len())
    }

    fn source_offset_for(&self, side: Side, row: usize, display_byte: usize) -> usize {
        let document = &self.document(side).document;
        if side != Side::Incoming {
            return source_offset_at(
                &self.alignment,
                document,
                row,
                side == Side::Left,
                display_byte,
                TAB_WIDTH,
            );
        }

        if let Some(line) = self.line_for_row(side, row) {
            return DisplayLine::from_source(
                document.content(line),
                document.lines()[line].content.start,
                TAB_WIDTH,
            )
            .source_offset(display_byte);
        }
        self.merge
            .as_ref()
            .expect("incoming pane")
            .display
            .rows()
            .iter()
            .skip(row)
            .find_map(|row| row.sources.incoming)
            .map_or(document.text().len(), |line| {
                document.lines()[line].content.start
            })
    }

    fn source_location_for_x_in(
        &self,
        side: Side,
        visual_row: usize,
        hit: HitX,
        projection: &wrapping::WrapProjection,
        window: &mut Window,
        cx: &App,
    ) -> SourceLocation {
        let (row, continuation) = projection.visual_location(visual_row);
        let Some(line) = self.line_for_row(side, row) else {
            return SourceLocation {
                projection: projection.identity(),
                side,
                glyph_offset: None,
                offset: self.source_offset_for(side, row, 0),
                logical_row: row,
                continuation: 0,
            };
        };

        let document = &self.document(side).document;
        let source_line = &document.lines()[line];
        let display =
            DisplayLine::from_source(document.content(line), source_line.content.start, TAB_WIDTH);
        let projected = projection.row(self, row);
        let segments = projected
            .as_deref()
            .map_or(&[][..], |row| row.segments(side));
        let Some(segment) = segments.get(continuation) else {
            let continuation = segments.len().saturating_sub(1);
            return SourceLocation {
                projection: projection.identity(),
                side,
                glyph_offset: None,
                offset: display.source_offset(display.text.len()),
                logical_row: row,
                continuation,
            };
        };

        let (HitX::Caret(x) | HitX::Glyph(x)) = hit;
        let display_offset = if segment.is_empty() {
            None
        } else if x <= 0.0 {
            Some(segment.start)
        } else {
            let text = &display.text[segment.clone()];
            let run = TextRun {
                len: text.len(),
                font: Font {
                    family: cx.theme().mono_font_family.clone(),
                    ..Font::default()
                },
                color: cx.theme().foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let shaped = window.text_system().shape_line(
                text.to_owned().into(),
                cx.theme().mono_font_size,
                &[run],
                None,
            );

            let index = match hit {
                HitX::Caret(_) => Some(shaped.closest_index_for_x(px(x))),
                HitX::Glyph(_) => shaped.index_for_x(px(x)),
            };
            index.map(|index| segment.start + index)
        };
        let glyph_offset = match hit {
            HitX::Glyph(_) => display_offset.and_then(|byte| display.glyph_source_offset(byte)),
            HitX::Caret(_) => None,
        };

        SourceLocation {
            glyph_offset,
            projection: projection.identity(),
            side,
            offset: display.source_offset(display_offset.unwrap_or(segment.end)),
            logical_row: row,
            continuation,
        }
    }

    fn visual_affinity_for_offset(
        &self,
        side: Side,
        offset: usize,
        prefer_previous: bool,
        projection: &wrapping::WrapProjection,
    ) -> Option<VisualAffinity> {
        let row = self.row_for_source(side, offset);
        let line = self.line_for_row(side, row)?;
        let document = &self.document(side).document;
        let source_line = &document.lines()[line];
        let display =
            DisplayLine::from_source(document.content(line), source_line.content.start, TAB_WIDTH);
        let display_offset = display.display_offset(offset);
        let projected = projection.row(self, row)?;
        let matching = projected
            .segments(side)
            .iter()
            .enumerate()
            .filter(|(_, segment)| {
                segment.start <= display_offset && display_offset <= segment.end
            });
        let continuation = if prefer_previous {
            matching.map(|(index, _)| index).next()
        } else {
            matching.map(|(index, _)| index).next_back()
        }?;

        Some(VisualAffinity {
            projection: projection.identity(),
            side,
            offset,
            logical_row: row,
            continuation,
        })
    }

    fn geometry(&self) -> EditorGeometry {
        let bounds = self.content_bounds.get();
        let horizontal_scrollbar_height = self.horizontal_scrollbar_visibility.height();

        EditorGeometry::new(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            (f32::from(bounds.size.width) - scrollbar::WIDTH).max(0.0),
            (f32::from(bounds.size.height) - FOOTER_HEIGHT - horizontal_scrollbar_height).max(0.0),
            HEADER_HEIGHT,
            GUTTER_WIDTH,
            LINE_HEIGHT,
        )
        .with_center_width(if self.show_connections {
            connections::WIDTH
        } else {
            0.0
        })
        .with_merge_layout(self.merge.is_some())
        .with_divider_ratios(self.divider_ratios)
    }

    fn pointer_hit(&self, position: gpui_kit::Point<Pixels>) -> LocalHit {
        self.geometry().hit(
            f32::from(position.x),
            f32::from(position.y),
            self.vertical_scroll,
            self.horizontal_scroll,
        )
    }

    fn source_location_at(
        &self,
        position: gpui_kit::Point<Pixels>,
        window: &mut Window,
        cx: &App,
    ) -> SourceLocation {
        let hit = self.pointer_hit(position);

        self.pointer_location(&hit, SelectionUnit::Caret, window, cx)
    }

    fn pointer_location(
        &self,
        hit: &LocalHit,
        unit: SelectionUnit,
        window: &mut Window,
        cx: &App,
    ) -> SourceLocation {
        let side = Side::from_hit(hit);
        let projection = self.wrap_projection(window, cx);
        let x = if unit == SelectionUnit::Word && !hit.in_gutter {
            HitX::Glyph(hit.text_x)
        } else {
            HitX::Caret(hit.text_x)
        };

        self.source_location_for_x_in(side, hit.row, x, &projection, window, cx)
    }

    fn selection_unit_range(
        &self,
        location: SourceLocation,
        unit: SelectionUnit,
    ) -> Option<Range<usize>> {
        if unit == SelectionUnit::Caret {
            return None;
        }

        let line = self.line_for_row(location.side, location.logical_row)?;
        let document = &self.document(location.side).document;
        let source = &document.lines()[line];
        if unit == SelectionUnit::Line {
            return Some(source.full.clone());
        }

        let start = source.content.start;
        let range = word_at(document.content(line), location.glyph_offset? - start)?;

        Some(start + range.start..start + range.end)
    }

    #[cfg(test)]
    fn source_offset_at(
        &self,
        position: gpui_kit::Point<Pixels>,
        window: &mut Window,
        cx: &App,
    ) -> (Side, usize) {
        let location = self.source_location_at(position, window, cx);

        (location.side, location.offset)
    }

    fn narrowest_text_width(&self, geometry: EditorGeometry) -> f32 {
        let width = Side::Left
            .text_width(geometry)
            .min(Side::Right.text_width(geometry));
        if self.merge.is_some() {
            width.min(Side::Incoming.text_width(geometry))
        } else {
            width
        }
    }

    fn max_horizontal_scroll(&self, window: &mut Window, cx: &App) -> f32 {
        if self.word_wrap.enabled() {
            return 0.0;
        }

        let theme = cx.theme();
        let run = TextRun {
            len: 1,
            font: Font {
                family: theme.mono_font_family.clone(),
                ..Font::default()
            },
            color: theme.foreground,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let cell_width = f32::from(
            window
                .text_system()
                .shape_line(" ".into(), theme.mono_font_size, &[run], None)
                .width(),
        );

        let geometry = self.geometry();
        let marker_columns = if self.show_whitespace {
            whitespace::ENDING_LABEL_COLUMNS
        } else {
            0
        };

        let limit = |side: Side, columns| {
            horizontal_scroll_limit(
                columns + marker_columns,
                cell_width,
                side.text_width(geometry) - 2.0,
            )
        };
        let two_way = limit(Side::Left, self.left.max_display_columns)
            .max(limit(Side::Right, self.right.max_display_columns));
        self.merge.as_ref().map_or(two_way, |merge| {
            let result = if merge.show_base {
                two_way.max(limit(Side::Right, merge.base_columns))
            } else {
                two_way
            };
            result.max(limit(Side::Incoming, merge.incoming.max_display_columns))
        })
    }

    // A drag only owns byte offsets for the selection that started it.
    fn set_selection(&mut self, selection: impl Into<Option<Selection>>) {
        self.selection_drag = None;
        self.selection = selection.into();
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let hit = self.pointer_hit(event.position);
        let projection = self.wrap_projection(window, cx);
        let (logical_row, _) = projection.visual_location(hit.row);
        if self
            .merge
            .as_ref()
            .and_then(|merge| merge.display.rows().get(logical_row))
            .is_some_and(|row| !matches!(row.kind, merge::RowKind::Aligned))
        {
            // Merge chrome leaves the current selection intact. A drag can
            // still extend it from its existing anchor across these rows.
            self.selection_drag = self
                .selection
                .as_ref()
                .map(|s| SelectionDrag::caret(s.anchor));
            return;
        }

        self.reposition_vim();
        self.finish_composition();
        self.preferred_column = None;
        self.preferred_visual_x = None;

        self.focus.focus(window, cx);

        // Retiring a composition can restore conflict rows and invalidate the projection.
        let unit = SelectionUnit::for_click(event, &hit);
        let location = self.pointer_location(&hit, unit, window, cx);
        let side = location.side;
        if side != Side::Right {
            self.cancel_vim();
        }

        let (drag, head) = if let Some(origin) = self.selection_unit_range(location, unit) {
            let head = origin.end;

            (SelectionDrag { unit, origin }, head)
        } else {
            let anchor = self
                .selection
                .as_ref()
                .filter(|selection| event.modifiers.shift && selection.side == side)
                .map_or(location.offset, |selection| selection.anchor);

            (SelectionDrag::caret(anchor), location.offset)
        };

        self.selection = Some(Selection {
            side,
            anchor: drag.origin.start,
            head,
        });
        self.visual_affinity = (drag.unit == SelectionUnit::Caret).then(|| location.affinity());
        self.selection_drag = Some(drag);

        self.sync_vim_selection(cx);
        self.locate_pointer_change(event.position, window, cx);
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = &self.selection_drag else {
            return;
        };
        if !event.dragging() {
            return;
        }

        let hit = self.pointer_hit(event.position);
        let location = self.pointer_location(&hit, drag.unit, window, cx);
        if location.side != self.active_side() {
            return;
        }

        let target = self
            .selection_unit_range(location, drag.unit)
            .unwrap_or(location.offset..location.offset);
        let (anchor, head) = if target.start < drag.origin.start {
            (drag.origin.end, target.start)
        } else {
            (drag.origin.start, target.end.max(drag.origin.end))
        };

        self.selection = Some(Selection {
            side: location.side,
            anchor,
            head,
        });
        self.visual_affinity = (head == location.offset).then(|| location.affinity());

        self.sync_vim_selection(cx);
        self.locate_pointer_change(event.position, window, cx);
        cx.notify();
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.delta {
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
            ScrollDelta::Lines(delta) => (delta.x * LINE_HEIGHT, delta.y * LINE_HEIGHT),
        };
        let horizontal = if event.shift {
            delta.0 + delta.1
        } else {
            delta.0
        };
        let vertical = if event.shift { 0.0 } else { delta.1 };

        let projection = self.wrap_projection(window, cx);
        let max_vertical = self
            .geometry()
            .vertical_scroll_limit(projection.visual_rows());
        self.vertical_scroll = (self.vertical_scroll - vertical).clamp(0.0, max_vertical);

        let max_horizontal = self.max_horizontal_scroll(window, cx);
        self.horizontal_scroll = if self.word_wrap.enabled() {
            0.0
        } else {
            (self.horizontal_scroll - horizontal).clamp(0.0, max_horizontal)
        };

        cx.notify();
        cx.stop_propagation();
    }

    fn copy_selected(&mut self, _: &CopySelected, _: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let range = selection.range();
        if range.is_empty() {
            return;
        }

        let text = self
            .document(selection.side)
            .document
            .copy_range(range)
            .to_owned();

        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn visible_source_lines(
        &self,
        side: Side,
        display_rows: Range<usize>,
    ) -> Option<std::ops::RangeInclusive<usize>> {
        let mut lines = display_rows.filter_map(|row| self.line_for_row(side, row));
        let first = lines.next()?;
        let last = lines.last().unwrap_or(first);

        Some(first..=last)
    }

    fn text_highlights(
        &self,
        side: Side,
        pane: &PaneDocument,
        line_index: usize,
        display: &DisplayLine,
        highlighting: RowHighlighting<'_>,
        cx: &Context<Self>,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        let source_range = pane.document.lines()[line_index].content.clone();
        let syntax = highlighting.syntax.line(line_index);

        let selected = self.selection.as_ref().and_then(|selection| {
            if selection.side != side {
                return None;
            }

            let range = selection.range();
            let overlap = range.start.max(source_range.start)..range.end.min(source_range.end);
            (overlap.start < overlap.end).then(|| display.display_range(overlap))
        });

        let marked = (side == Side::Right)
            .then(|| self.marked_range())
            .flatten()
            .map(|range| display.display_range(range))
            .filter(|range| !range.is_empty());

        let found = self.find_line_matches(side, &source_range, display);

        let changed: Vec<_> = match side {
            Side::Left => &highlighting.intraline.left,
            Side::Right | Side::Incoming => &highlighting.intraline.right,
        }
        .iter()
        .map(|range| display.display_range(range.clone()))
        .filter(|range| !range.is_empty())
        .collect();

        highlighting::compose(
            display.text.len(),
            syntax,
            &highlighting::Overlays {
                changed: &changed,
                found: &found.found,
                selected: selected.as_ref(),
                current_found: found.current.as_ref(),
                marked: marked.as_ref(),
            },
            &highlighting::OverlayColors {
                changed: match side {
                    Side::Left => appearance::removed().emphasis,
                    Side::Right | Side::Incoming => appearance::added().emphasis,
                },
                selected: cx.theme().selection,
                found: appearance::find().found,
                current_found: appearance::find().current,
                foreground: cx.theme().foreground,
            },
        )
    }

    fn segment_highlights(
        highlights: &[(Range<usize>, HighlightStyle)],
        segment: &Range<usize>,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        highlights
            .iter()
            .filter_map(|(range, style)| {
                let start = range.start.max(segment.start);
                let end = range.end.min(segment.end);
                (start < end).then(|| (start - segment.start..end - segment.start, *style))
            })
            .collect()
    }

    fn row_colors(kind: DiffKind, side: Side) -> Option<appearance::DiffColors> {
        match (kind, side) {
            (DiffKind::Removed | DiffKind::Modified, Side::Left) => Some(appearance::removed()),
            (DiffKind::Added | DiffKind::Modified, Side::Right | Side::Incoming) => {
                Some(appearance::added())
            }
            _ => None,
        }
    }

    fn render_line_number(line_index: usize, color: gpui_kit::Hsla) -> impl IntoElement {
        div()
            .absolute()
            .left(px(RESTORE_WIDTH))
            .w(px(GUTTER_WIDTH - RESTORE_WIDTH - TEXT_INSET))
            .h(px(LINE_HEIGHT))
            .overflow_hidden()
            .text_right()
            .pr(px(8.0))
            .text_color(color)
            .child((line_index + 1).to_string())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one pane-row widget keeps aligned backgrounds, wrapped text, gutters, and markers together"
    )]
    fn render_pane_row(
        &self,
        side: Side,
        row_index: usize,
        projected: &wrapping::ProjectedRow,
        geometry: EditorGeometry,
        highlighting: RowHighlighting<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let top = display_units(projected.visual_start) * LINE_HEIGHT - self.vertical_scroll;
        let pane_width = side.pane_width(geometry);
        let text_viewport_width = side.text_width(geometry);

        let row = &self.alignment.rows()[row_index];
        let pane = self.document(side);
        let line = self.line_for_row(side, row_index);
        let kind = if side == Side::Incoming {
            let result = row.right.map(|line| self.right.document.full_line(line));
            let incoming = line.map(|line| pane.document.full_line(line));
            if result == incoming {
                DiffKind::Equal
            } else {
                DiffKind::Added
            }
        } else {
            row.kind
        };
        let colors = Self::row_colors(kind, side);
        let background = if line.is_none() {
            appearance::gap()
        } else {
            colors
                .as_ref()
                .map_or(cx.theme().background, |colors| colors.line)
        };

        let mut container = div()
            .absolute()
            .top(px(top))
            .left(px(self.pane_left(side)))
            .w(px(pane_width))
            .h(px(display_units(projected.height) * LINE_HEIGHT))
            .overflow_hidden()
            .bg(background);

        if let Some(line_index) = line {
            let source_line = &pane.document.lines()[line_index];
            let display = DisplayLine::from_source(
                pane.document.content(line_index),
                source_line.content.start,
                TAB_WIDTH,
            );
            let highlights =
                self.text_highlights(side, pane, line_index, &display, highlighting, cx);
            let mut text_area = div()
                .absolute()
                .left(px(GUTTER_WIDTH))
                .w(px(text_viewport_width))
                .h(px(display_units(projected.height) * LINE_HEIGHT))
                .overflow_hidden();

            for (continuation, segment) in projected.segments(side).iter().enumerate() {
                let text =
                    StyledText::new(SharedString::from(display.text[segment.clone()].to_owned()))
                        .with_highlights(Self::segment_highlights(&highlights, segment));
                let top = display_units(continuation) * LINE_HEIGHT;
                let whitespace = self.show_whitespace.then(|| {
                    self.render_whitespace(
                        &display,
                        pane.document.content(line_index),
                        source_line.ending,
                        segment.clone(),
                        top,
                        cx,
                    )
                });

                text_area = text_area
                    .child(
                        div()
                            .absolute()
                            .top(px(top))
                            .left(px(-self.horizontal_scroll))
                            .h(px(LINE_HEIGHT))
                            .whitespace_nowrap()
                            .child(text),
                    )
                    .children(whitespace);
            }

            container = container
                .child(Self::render_line_number(
                    line_index,
                    colors
                        .as_ref()
                        .map_or(cx.theme().muted_foreground, |colors| colors.marker),
                ))
                .child(text_area);
        }

        let current = self
            .navigation
            .current(&self.alignment)
            .is_some_and(|index| self.alignment.blocks()[index].rows.contains(&row_index));
        let marker = if current {
            Some(cx.theme().primary)
        } else {
            colors.map(|colors| colors.marker)
        };

        if let Some(marker) = marker {
            container = container.child(
                div()
                    .absolute()
                    .left(px(GUTTER_WIDTH - TEXT_INSET - 3.0))
                    .top(px(0.0))
                    .w(px(if current { 3.0 } else { 2.0 }))
                    .h(px(display_units(projected.height) * LINE_HEIGHT))
                    .bg(marker),
            );
        }

        container
    }
}

impl gpui_kit::EventEmitter<DirtyChanged> for AlignedEditor {}
impl gpui_kit::EventEmitter<PaneFocusBoundary> for AlignedEditor {}
impl gpui_kit::EventEmitter<WordWrapChanged> for AlignedEditor {}

#[cfg(test)]
impl AlignedEditor {
    pub(crate) fn active_pane_index(&self) -> usize {
        match self.active_side() {
            Side::Left => 0,
            Side::Right => 1,
            Side::Incoming => 2,
        }
    }
}

impl Focusable for AlignedEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AlignedEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = cx.entity();
        self.refresh_find();
        let find_bar = self.render_find_bar(cx);

        // Build viewport-dependent content only after this frame's layout has
        // assigned its size, including when a previously hidden tab is activated.
        let content = container_query(move |size, window, cx| {
            editor.update(cx, |editor, cx| {
                let mut bounds = editor.content_bounds.get();
                bounds.size = size;
                editor.content_bounds.set(bounds);
                editor.resolve_initial_change_viewport(window, cx);

                editor.render_content(window, cx)
            })
        });

        // The find field is a sibling of the editor surface so its keys bypass
        // the editor's key context and Vim capture.
        div()
            .relative()
            .size_full()
            .child(content)
            .children(find_bar)
    }
}

impl AlignedEditor {
    #[expect(
        clippy::too_many_lines,
        reason = "one declarative GPUI widget tree keeps input bindings, clipping, and overlays in their rendering order"
    )]
    fn render_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let max_horizontal_scroll = self.max_horizontal_scroll(window, cx);
        self.horizontal_scrollbar_visibility = if max_horizontal_scroll > 0.0 {
            HorizontalScrollbarVisibility::Visible
        } else {
            self.horizontal_scrollbar_grab = None;
            HorizontalScrollbarVisibility::Hidden
        };

        let geometry = self.geometry();
        let projection = self.wrap_projection(window, cx);
        let width = geometry.content_width();
        let pane_width = geometry.pane_width();

        self.horizontal_scroll = self.horizontal_scroll.min(max_horizontal_scroll);
        self.vertical_scroll = self
            .vertical_scroll
            .min(geometry.vertical_scroll_limit(projection.visual_rows()));

        let first_visual_row = whole_rows(self.vertical_scroll / LINE_HEIGHT);
        let visible_count =
            whole_rows((geometry.rows_viewport_height() / LINE_HEIGHT).ceil()) + OVERSCAN_ROWS;
        let end_visual_row = (first_visual_row + visible_count).min(projection.visual_rows());
        let visible_rows = projection.visible_logical_rows(first_visual_row..end_visual_row);
        let theme = &cx.theme().highlight_theme;
        let left_syntax = self.left.syntax_cache.borrow_mut().visible(
            self.left.highlighter.as_ref(),
            &self.left.document,
            self.visible_source_lines(Side::Left, visible_rows.clone()),
            theme,
            TAB_WIDTH,
        );
        let right_syntax = self.right.syntax_cache.borrow_mut().visible(
            self.right.highlighter.as_ref(),
            &self.right.document,
            self.visible_source_lines(Side::Right, visible_rows.clone()),
            theme,
            TAB_WIDTH,
        );
        let incoming_syntax = self.merge.as_ref().map_or_else(Default::default, |merge| {
            merge.incoming.syntax_cache.borrow_mut().visible(
                merge.incoming.highlighter.as_ref(),
                &merge.incoming.document,
                self.visible_source_lines(Side::Incoming, visible_rows.clone()),
                theme,
                TAB_WIDTH,
            )
        });

        let mut rows = div()
            .id("rows-viewport")
            .test_support()
            .absolute()
            .top(px(HEADER_HEIGHT))
            .left(px(0.0))
            .w(px(width))
            .h(px(geometry.rows_viewport_height()))
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|editor, _, _, _| editor.selection_drag = None),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|editor, _, _, _| editor.selection_drag = None),
            );

        for row_index in visible_rows.clone() {
            let projected = projection
                .row(self, row_index)
                .expect("visible projection row");
            let top = display_units(projected.visual_start) * LINE_HEIGHT - self.vertical_scroll;
            match self
                .merge
                .as_ref()
                .map(|merge| &merge.display.rows()[row_index].kind)
            {
                Some(merge::RowKind::ConflictHeader(id)) => {
                    rows = rows.child(self.render_merge_header(*id, top, geometry, cx));
                    continue;
                }
                Some(merge::RowKind::Base(base)) => {
                    rows = rows
                        .child(self.render_base_preview_row(base, &projected, top, geometry, cx));
                    continue;
                }
                Some(merge::RowKind::Aligned) | None => {}
            }

            // Fine-grained work is viewport-only and shared by both cells.
            let intraline =
                self.alignment
                    .intraline(&self.left.document, &self.right.document, row_index);

            rows = rows
                .child(self.render_pane_row(
                    Side::Left,
                    row_index,
                    &projected,
                    geometry,
                    RowHighlighting {
                        syntax: &left_syntax,
                        intraline: &intraline,
                    },
                    cx,
                ))
                .child(self.render_pane_row(
                    Side::Right,
                    row_index,
                    &projected,
                    geometry,
                    RowHighlighting {
                        syntax: &right_syntax,
                        intraline: &intraline,
                    },
                    cx,
                ));
            if self.merge.is_some() {
                let result = self
                    .line_for_row(Side::Right, row_index)
                    .map_or("", |line| self.right.document.content(line));
                let incoming = self
                    .line_for_row(Side::Incoming, row_index)
                    .map_or("", |line| {
                        self.document(Side::Incoming).document.content(line)
                    });
                let intraline = IntralineDiff::between(result, incoming);
                rows = rows.child(self.render_pane_row(
                    Side::Incoming,
                    row_index,
                    &projected,
                    geometry,
                    RowHighlighting {
                        syntax: &incoming_syntax,
                        intraline: &intraline,
                    },
                    cx,
                ));
            }
        }

        if self.focus.is_focused(window)
            && let Some(selection) = &self.selection
        {
            let cursor = if Self::vim_enabled(cx) {
                self.vim.cursor(yori_document::editing::TextSelection {
                    anchor: selection.anchor,
                    head: selection.head,
                })
            } else {
                selection.head
            };
            let (row, x) = self.source_position_in(selection.side, cursor, &projection, window, cx);
            let modal_cursor = Self::vim_enabled(cx) && self.vim.mode() != yori::vim::Mode::Insert;
            let caret_width = if modal_cursor {
                let next = yori_document::editing::next_grapheme(
                    self.document(selection.side).document.text(),
                    cursor,
                );
                let (next_row, next_x) =
                    self.source_position_in(selection.side, next, &projection, window, cx);
                if row == next_row {
                    (next_x - x).max(8.0)
                } else {
                    8.0
                }
            } else {
                1.0
            };
            let caret_color = if modal_cursor {
                cx.theme().foreground.opacity(0.35)
            } else {
                cx.theme().foreground
            };

            rows = rows.child(
                div()
                    .absolute()
                    .left(px(self.pane_left(selection.side) + GUTTER_WIDTH))
                    .top(px(0.0))
                    .w(px(selection.side.text_width(geometry)))
                    .h(px(geometry.rows_viewport_height()))
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .left(px(x - self.horizontal_scroll))
                            .top(px(display_units(row) * LINE_HEIGHT - self.vertical_scroll))
                            .w(px(caret_width))
                            .h(px(LINE_HEIGHT))
                            .bg(caret_color),
                    ),
            );
        }

        if self.merge.is_none() {
            rows = rows.child(self.render_restore_controls(geometry, &projection, cx));
        } else {
            rows = rows.child(self.render_merge_conflict_controls(geometry, &projection, cx));
        }

        let input_entity = cx.entity();
        let input_focus = self.focus.clone();
        let measured_content_bounds = Rc::clone(&self.content_bounds);

        div()
            .id("aligned-editor")
            .test_support()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .overflow_hidden()
            .cursor_text()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .line_height(px(LINE_HEIGHT))
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .capture_key_down(cx.listener(Self::vim_key))
            .on_action(cx.listener(Self::previous_change))
            .on_action(cx.listener(Self::next_change))
            .on_action(cx.listener(Self::focus_previous_pane))
            .on_action(cx.listener(Self::focus_next_pane))
            .on_action(cx.listener(Self::toggle_word_wrap))
            .on_action(cx.listener(Self::open_find))
            .on_action(cx.listener(Self::find_next))
            .on_action(cx.listener(Self::find_previous))
            .on_action(cx.listener(Self::restore_selected_lines))
            .on_action(cx.listener(Self::copy_selected))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::insert_tab))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(|this, _: &MoveLeft, w, cx| {
                this.move_cursor(Motion::Left, false, w, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveRight, w, cx| {
                this.move_cursor(Motion::Right, false, w, cx);
            }))
            .on_action(
                cx.listener(|this, _: &MoveUp, w, cx| this.move_cursor(Motion::Up, false, w, cx)),
            )
            .on_action(cx.listener(|this, _: &MoveDown, w, cx| {
                this.move_cursor(Motion::Down, false, w, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectLeft, w, cx| {
                this.move_cursor(Motion::Left, true, w, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectRight, w, cx| {
                this.move_cursor(Motion::Right, true, w, cx);
            }))
            .on_action(
                cx.listener(|this, _: &SelectUp, w, cx| this.move_cursor(Motion::Up, true, w, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectDown, w, cx| {
                this.move_cursor(Motion::Down, true, w, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveHome, w, cx| {
                this.move_cursor(Motion::Home, false, w, cx);
            }))
            .on_action(
                cx.listener(|this, _: &MoveEnd, w, cx| this.move_cursor(Motion::End, false, w, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectHome, w, cx| {
                this.move_cursor(Motion::Home, true, w, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectEnd, w, cx| {
                this.move_cursor(Motion::End, true, w, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveStart, w, cx| {
                this.move_cursor(Motion::Start, false, w, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveFinish, w, cx| {
                this.move_cursor(Motion::Finish, false, w, cx);
            }))
            .on_scroll(cx.listener(Self::scroll))
            .on_prepaint(move |bounds, _, _| {
                // Input uses the same frame's window-local origin and size.
                measured_content_bounds.set(bounds);
            })
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        if input_entity.read(cx).right_selection().is_some()
                            && input_entity.read(cx).accepts_text(cx)
                        {
                            window.handle_input(
                                &input_focus,
                                ElementInputHandler::new(bounds, input_entity.clone()),
                                cx,
                            );
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(rows)
            .child(self.render_scrollbar(&projection, cx))
            .children(
                self.horizontal_scrollbar_visibility
                    .is_visible()
                    .then(|| self.render_horizontal_scrollbar(max_horizontal_scroll, cx)),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(pane_width))
                    .w(px(geometry.center_width()))
                    .h(px(HEADER_HEIGHT))
                    .bg(cx.theme().secondary)
                    .border_b_1()
                    .border_color(cx.theme().border),
            )
            .child(self.render_footer(geometry, cx))
            .child(self.render_pane_header(Side::Left, pane_width, cx))
            .child(self.render_pane_header(Side::Right, geometry.right_pane_width(), cx))
            .children(self.merge.as_ref().map(|_| {
                self.render_pane_header(Side::Incoming, geometry.incoming_pane_width(), cx)
            }))
            .children(
                [pane_width, geometry.incoming_pane_left()]
                    .into_iter()
                    .take(if self.merge.is_some() { 2 } else { 1 })
                    .enumerate()
                    .map(|(divider, x)| {
                        crate::pane_resize::handle(
                            "editor-divider",
                            divider,
                            x,
                            FOOTER_HEIGHT + self.horizontal_scrollbar_visibility.height(),
                            move |editor: &mut Self, x, _, cx| {
                                let ratios = editor.geometry().resized_dividers(divider, x);
                                if ratios != editor.divider_ratios {
                                    editor.divider_ratios = ratios;
                                    cx.notify();
                                }
                            },
                            cx,
                        )
                    }),
            )
    }
}

pub(crate) fn fixed_key_bindings() -> Vec<KeyBinding> {
    input::fixed_key_bindings()
}

pub(super) fn init(cx: &mut App) {
    crate::config::init_transient(cx);
    crate::keymap::init(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext, component::highlighter::HighlightTheme};
    use yori_document::editing::TextSelection;

    #[test]
    fn word_selection_stops_at_member_access_and_keeps_identifier_graphemes() {
        let text = "FieldSpec.OptionLocator";
        assert_eq!(word_at(text, 8), Some(0..9));
        assert_eq!(word_at(text, 9), Some(9..10));
        assert_eq!(word_at(text, 10), Some(10..text.len()));
        assert_eq!(word_at(text, text.len()), None);

        let name = "cafe\u{301}_2";
        assert_eq!(word_at(name, 3), Some(0..name.len()));
    }

    fn pane(text: &str) -> PaneDocument {
        PaneDocument::new_highlighted(
            PathBuf::from("fixture.rs"),
            Document::from_bytes(text.as_bytes().to_vec()).unwrap(),
        )
    }

    #[gpui_kit::test]
    fn background_highlighting_cannot_overwrite_a_replaced_pane(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::component::init(cx);
            crate::appearance::init(cx);
            crate::editor::init(cx);
        });

        let mut editor = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                AlignedEditor::new(
                    PaneDocument::new(
                        "baseline.rs".into(),
                        Document::from_bytes(b"fn baseline() {}\n".to_vec()).unwrap(),
                    ),
                    PaneDocument::new(
                        "current.rs".into(),
                        Document::from_bytes(b"fn old() {}\n".to_vec()).unwrap(),
                    ),
                    window,
                    cx,
                )
            });
            editor = Some(view.clone());

            gpui_kit::component::Root::new(view, window, cx)
        });
        let editor = editor.unwrap();

        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.right = PaneDocument::new(
                    "current.rs".into(),
                    Document::from_bytes(b"fn replacement() {}\n".to_vec()).unwrap(),
                );
                editor.schedule_highlighting(Side::Right, window, cx);
            });
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            let editor = editor.read(cx);
            assert_eq!(editor.right.document.text(), "fn replacement() {}\n");
            assert_eq!(
                editor
                    .right
                    .highlighter
                    .as_ref()
                    .unwrap()
                    .text()
                    .to_string(),
                editor.right.document.text()
            );
        });
    }

    #[test]
    fn dirty_state_tracks_loaded_local_bytes_not_the_comparison_baseline() {
        let mut document = Document::from_bytes(b"local\r\n".to_vec()).unwrap();
        let mut dirty = DirtyState::new(document.text());
        let mut history = EditHistory::default();
        assert!(!dirty.modified);

        let edit = history
            .replace(&mut document, TextSelection::caret(0), 0..5, "baseline")
            .unwrap();
        assert!(dirty.update(document.text()));
        assert!(dirty.modified);
        assert!(!dirty.update(document.text()));

        let undo = history
            .undo(&mut document, edit.selection)
            .unwrap()
            .unwrap();
        assert!(dirty.update(document.text()));
        assert!(!dirty.modified);

        history.redo(&mut document, undo.selection).unwrap();
        assert!(dirty.update(document.text()));
        assert!(dirty.modified);
    }

    #[test]
    fn syntax_refresh_matches_a_fresh_parse_after_edit_and_undo() {
        let mut pane = pane("fn greet() {\n    let name = \"hello\";\n}\n");
        let original = pane.document.text().to_owned();
        let mut history = EditHistory::default();
        let offset = original.find("hello").unwrap();
        let selection = TextSelection {
            anchor: offset,
            head: offset + 5,
        };

        let edit = history
            .replace(
                &mut pane.document,
                selection,
                selection.range(),
                "界\\nworld",
            )
            .unwrap();
        pane.refresh_after_edit(&edit);

        let fresh = PaneDocument::new_highlighted(pane.path.clone(), pane.document.clone());
        let theme = HighlightTheme::default_dark();
        let range = 0..pane.document.text().len();
        let expected = fresh
            .highlighter
            .as_ref()
            .unwrap()
            .styles(&range, theme.as_ref());

        assert_ne!(expected, []);
        assert_eq!(
            pane.highlighter
                .as_ref()
                .unwrap()
                .styles(&range, theme.as_ref()),
            expected
        );

        let undo = history
            .undo(&mut pane.document, edit.selection)
            .unwrap()
            .unwrap();
        pane.refresh_after_edit(&undo);

        assert_eq!(pane.document.text(), original);
        assert_eq!(
            pane.highlighter.as_ref().unwrap().text().to_string(),
            original
        );
    }

    #[test]
    #[ignore = "explicit 5k editing latency measurement"]
    fn five_thousand_line_edit_refresh_and_realign() {
        use std::fmt::Write as _;

        let mut source = String::new();
        for line in 0..5_000 {
            writeln!(source, "fn row_{line}() -> usize {{ {line} }}").unwrap();
        }

        let left = Document::from_bytes(source.as_bytes().to_vec()).unwrap();
        let mut pane = pane(&source);
        let mut history = EditHistory::default();

        let started = std::time::Instant::now();
        for _ in 0..10 {
            let edit = history
                .replace(
                    &mut pane.document,
                    TextSelection::caret(0),
                    0..0,
                    "// note\n",
                )
                .unwrap();
            pane.refresh_after_edit(&edit);

            let alignment = Alignment::between(&left, &pane.document);
            assert_eq!(alignment.rows().len(), 5_001);

            let undo = history
                .undo(&mut pane.document, edit.selection)
                .unwrap()
                .unwrap();
            pane.refresh_after_edit(&undo);

            assert_eq!(
                Alignment::between(&left, &pane.document).rows().len(),
                5_000
            );
        }

        eprintln!(
            "5k: 20 edit/syntax/realignment operations in {:?}",
            started.elapsed()
        );
        assert_eq!(pane.document.text(), source);
    }
}
