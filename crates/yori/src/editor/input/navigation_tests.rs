//! Keyboard focus and pointer selection across aligned source panes.

use std::fmt::Write as _;

use super::*;
use crate::editor::PaneDocument;
use gpui_kit::component::Root;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext, Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext};
use yori::geometry::display_units;
use yori_document::Document;

fn harness<'a>(
    cx: &'a mut TestAppContext,
    baseline: &str,
    local: &str,
) -> (Entity<AlignedEditor>, &'a mut VisualTestContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::appearance::init(cx);
        crate::editor::init(cx);
    });

    let baseline = baseline.to_owned();
    let local = local.to_owned();
    let mut editor = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let pane = |text: &str| {
            PaneDocument::new(
                "fixture.txt".into(),
                Document::from_bytes(text.as_bytes().to_vec()).unwrap(),
            )
        };
        let view = cx.new(|cx| AlignedEditor::new(pane(&baseline), pane(&local), window, cx));
        editor = Some(view.clone());

        Root::new(view, window, cx)
    });
    cx.update(TestWindowExt::render_frame);
    cx.run_until_parked();

    (editor.unwrap(), cx)
}

fn set_caret(
    editor: &Entity<AlignedEditor>,
    side: Side,
    offset: usize,
    window: &mut Window,
    cx: &mut App,
) {
    editor.update(cx, |editor, cx| {
        editor.selection = Some(Selection {
            side,
            anchor: offset,
            head: offset,
        });
        editor.focus.focus(window, cx);
        cx.notify();
    });
    window.render_frame(cx);
}

#[gpui_kit::test]
fn pane_switching_preserves_shaped_columns_across_unicode_and_tabs(cx: &mut TestAppContext) {
    let (editor, cx) = harness(cx, "éxyz\n\tfoo\n", "abcd\n    foo\n");

    cx.update(|window, cx| {
        set_caret(&editor, Side::Right, 1, window, cx);
        window.press("ctrl-h", cx);
        assert_eq!(editor.read(cx).selection.as_ref().unwrap().head, 2);
        window.press("ctrl-l", cx);
        assert_eq!(editor.read(cx).selection.as_ref().unwrap().head, 1);

        set_caret(&editor, Side::Right, 9, window, cx);
        window.press("ctrl-h", cx);
        assert_eq!(editor.read(cx).selection.as_ref().unwrap().head, 7);
        window.press("ctrl-l", cx);
        assert_eq!(editor.read(cx).selection.as_ref().unwrap().head, 9);
    });
}

#[gpui_kit::test]
fn pane_switching_reveals_the_nearest_caret_across_a_long_alignment_gap(cx: &mut TestAppContext) {
    let mut local = String::from("start\n");
    for line in 0..100 {
        writeln!(local, "inserted {line}").unwrap();
    }
    local.push_str("end\n");
    let (editor, cx) = harness(cx, "start\nend\n", &local);

    cx.update(|window, cx| {
        set_caret(&editor, Side::Right, "start\n".len(), window, cx);
        editor.update(cx, |editor, _| editor.vertical_scroll = 0.0);

        window.press("ctrl-h", cx);

        let editor = editor.read(cx);
        let selection = editor.selection.as_ref().unwrap();
        assert_eq!(selection.side, Side::Left);
        let row = editor.row_for_source(Side::Left, selection.head);
        assert!(
            row > 50,
            "the gap should map to the distant baseline boundary"
        );

        let caret_top = display_units(row) * LINE_HEIGHT;
        let viewport_bottom = editor.vertical_scroll + editor.geometry().rows_viewport_height();
        assert!(caret_top >= editor.vertical_scroll);
        assert!(caret_top + LINE_HEIGHT <= viewport_bottom + f32::EPSILON);
    });
}

fn pointer_at(
    editor: &Entity<AlignedEditor>,
    side: Side,
    offset: usize,
    cx: &mut VisualTestContext,
) -> gpui_kit::Point<Pixels> {
    cx.update(|window, cx| {
        let view = editor.read(cx);
        let origin = view.content_bounds.get().origin;
        let (row, x) = view.source_position(side, offset, window, cx);

        point(
            origin.x + px(view.pane_left(side) + GUTTER_WIDTH + x + 1.0),
            origin.y + px(HEADER_HEIGHT + display_units(row) * LINE_HEIGHT + 1.0),
        )
    })
}

fn press_at(position: gpui_kit::Point<Pixels>, click_count: usize, cx: &mut VisualTestContext) {
    cx.simulate_event(gpui_kit::MouseDownEvent {
        button: MouseButton::Left,
        position,
        click_count,
        ..Default::default()
    });
}

#[gpui_kit::test]
fn deleting_a_word_while_dragging_cannot_reselect_deleted_bytes(cx: &mut TestAppContext) {
    let (editor, cx) = harness(cx, "abcdef", "abcdef");
    let position = pointer_at(&editor, Side::Right, 1, cx);

    press_at(position, 2, cx);
    cx.update(|_, cx| {
        assert_eq!(editor.read(cx).right_selection().unwrap().range(), 0..6);
    });

    cx.simulate_keystrokes("delete");
    let moved = point(position.x + px(1.0), position.y);
    cx.simulate_mouse_move(moved, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(moved, MouseButton::Left, Modifiers::default());
    cx.dispatch_action(CopySelected);

    cx.update(|_, cx| {
        let view = editor.read(cx);
        assert_eq!(view.right.document.text(), "");
        assert_eq!(view.right_selection().unwrap().range(), 0..0);
    });
}

#[gpui_kit::test]
fn switching_panes_cancels_a_word_drag(cx: &mut TestAppContext) {
    let (editor, cx) = harness(cx, "a", "abcdef");
    let right = pointer_at(&editor, Side::Right, 1, cx);
    let left = pointer_at(&editor, Side::Left, 0, cx);

    press_at(right, 2, cx);
    cx.simulate_keystrokes("ctrl-h");
    cx.simulate_mouse_move(left, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(left, MouseButton::Left, Modifiers::default());

    cx.update(|_, cx| {
        let selection = editor.read(cx).selection.as_ref().unwrap();
        assert_eq!(selection.side, Side::Left);
        assert_eq!(selection.range(), 1..1);
    });
}

#[gpui_kit::test]
fn dragging_extends_by_the_clicked_unit_in_both_directions(cx: &mut TestAppContext) {
    let text = "first line\ncafé_name = 42;\r\nlast line";
    let (editor, cx) = harness(cx, text, text);
    let at = |offset, cx: &mut VisualTestContext| pointer_at(&editor, Side::Left, offset, cx);
    let start = at(text.find("café").unwrap(), cx);
    let within = at(text.find("fé").unwrap(), cx);
    let before = at(2, cx);
    let after = at(text.find("last line").unwrap() + 1, cx);
    let selected = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let selection = editor.read(cx).selection.as_ref().unwrap();
            assert_eq!(selection.side, Side::Left);

            &text[selection.range()]
        })
    };

    for (count, initial, forward, backward) in [
        (1, "", "café_name = 42;\r\nl", "rst line\n"),
        (
            2,
            "café_name",
            "café_name = 42;\r\nlast",
            "first line\ncafé_name",
        ),
        (
            3,
            "café_name = 42;\r\n",
            "café_name = 42;\r\nlast line",
            "first line\ncafé_name = 42;\r\n",
        ),
    ] {
        press_at(start, count, cx);
        assert_eq!(selected(cx), initial);

        cx.simulate_mouse_move(after, MouseButton::Left, Modifiers::default());
        assert_eq!(selected(cx), forward);

        cx.simulate_mouse_move(before, MouseButton::Left, Modifiers::default());
        assert_eq!(selected(cx), backward);

        cx.simulate_mouse_move(within, MouseButton::Left, Modifiers::default());
        assert_eq!(selected(cx), if count == 1 { "ca" } else { initial });
        cx.simulate_mouse_up(within, MouseButton::Left, Modifiers::default());
    }
}

#[gpui_kit::test]
fn clicking_a_continuation_selects_the_source_word_or_full_crlf_line(cx: &mut TestAppContext) {
    let identifier = "a".repeat(2048);
    let line = format!("{identifier};\r\n");
    let text = format!("before\n{line}after");
    let (editor, cx) = harness(cx, &text, &text);

    let continuation = cx.update(|window, cx| {
        editor.update(cx, |view, cx| view.set_word_wrap(true, cx));
        window.render_frame(cx);

        let view = editor.read(cx);
        let origin = view.content_bounds.get().origin;

        point(
            origin.x + px(view.pane_left(Side::Right) + GUTTER_WIDTH + 1.0),
            origin.y + px(HEADER_HEIGHT + 2.0 * LINE_HEIGHT + 1.0),
        )
    });

    for (count, expected) in [(2, identifier.as_str()), (3, line.as_str())] {
        press_at(continuation, count, cx);
        cx.simulate_mouse_up(continuation, MouseButton::Left, Modifiers::default());

        cx.update(|_, cx| {
            let range = editor.read(cx).right_selection().unwrap().range();
            assert_eq!(&text[range], expected);
        });
    }
}

#[gpui_kit::test]
fn shift_click_extends_from_the_word_anchor_even_on_a_repeated_click(cx: &mut TestAppContext) {
    let text = "one two three";
    let (editor, cx) = harness(cx, text, text);
    let word = pointer_at(&editor, Side::Right, 5, cx);
    let target = pointer_at(&editor, Side::Right, 10, cx);

    press_at(word, 2, cx);
    cx.simulate_mouse_up(word, MouseButton::Left, Modifiers::default());

    for click_count in 1..=3 {
        let modifiers = Modifiers {
            shift: true,
            ..Default::default()
        };
        cx.simulate_event(gpui_kit::MouseDownEvent {
            button: MouseButton::Left,
            position: target,
            click_count,
            modifiers,
            ..Default::default()
        });
        cx.simulate_mouse_up(target, MouseButton::Left, modifiers);

        cx.update(|_, cx| {
            let range = editor.read(cx).right_selection().unwrap().range();
            assert_eq!(&text[range], "two th");
        });
    }
}

#[gpui_kit::test]
fn review_refresh_keeps_a_drag_only_while_its_source_is_unchanged(cx: &mut TestAppContext) {
    let text = "one two three";
    let (editor, cx) = harness(cx, text, text);
    let start = pointer_at(&editor, Side::Right, 5, cx);
    let end = pointer_at(&editor, Side::Right, 9, cx);
    let refresh = |local: &str, cx: &mut VisualTestContext| {
        let pane = |text: &str| {
            let document = Document::from_bytes(text.as_bytes().to_vec()).unwrap();

            PaneDocument::new("fixture.txt".into(), document)
        };

        cx.update(|window, cx| {
            editor.update(cx, |view, cx| {
                view.refresh_review_diff(pane("new baseline"), pane(local), true, true, window, cx);
            });
            window.render_frame(cx);
        });
    };

    press_at(start, 2, cx);
    refresh(text, cx);
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());

    cx.update(|_, cx| {
        let range = editor.read(cx).right_selection().unwrap().range();
        assert_eq!(&text[range], "two three");
    });

    refresh("x", cx);
    cx.simulate_mouse_move(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(start, MouseButton::Left, Modifiers::default());

    cx.update(|_, cx| {
        assert_eq!(editor.read(cx).right_selection().unwrap().range(), 1..1);
    });
}
