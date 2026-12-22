use super::*;

use crate::test_ui::{
    button, click_at, key_press, painted_rect, painted_rects, painted_spans, painted_text,
    raw_input_at, repaint_delay, run_panel,
};

const SCREEN: egui::Vec2 = egui::vec2(1000.0, 700.0);
/// Deliberately not the real home directory: the folders page's fallback
/// wording is the one every other test should see, whatever machine it runs on.
const ROOT: &str = "/srv/projects";
/// The shortcut in force, as the app would pass it in.
const HOTKEY: &str = "Ctrl+Shift+F";

fn roots() -> Vec<String> {
    vec![ROOT.to_string()]
}

/// A tour parked on `page` with that page's arrival already dealt with:
/// what every test about the *rendering* of a page wants.
fn at(page: usize) -> Tutorial {
    Tutorial {
        page,
        entered_page: Some(page),
        ..Default::default()
    }
}

/// A tour about to show `page` for the first time, so entering it still has
/// its tab to ask for and its typing to start.
fn entering(page: usize) -> Tutorial {
    Tutorial {
        page,
        ..Default::default()
    }
}

fn page_titled(title: &str) -> usize {
    PAGES
        .iter()
        .position(|p| p.title == title)
        .unwrap_or_else(|| panic!("no page titled {title:?}"))
}

fn window_rect(ctx: &egui::Context) -> egui::Rect {
    ctx.memory(|m| m.area_rect(egui::Id::new(WINDOW_ID)))
        .expect("the tour's window")
}

/// One pass with the search box empty, and what the tour asked for during it.
fn pass(
    ctx: &egui::Context,
    tour: &mut Tutorial,
    events: Vec<egui::Event>,
    time: f64,
) -> (egui::FullOutput, TourActions) {
    pass_holding(ctx, tour, events, time, "")
}

/// [`pass`] with `query` in the search box.
fn pass_holding(
    ctx: &egui::Context,
    tour: &mut Tutorial,
    events: Vec<egui::Event>,
    time: f64,
    query: &str,
) -> (egui::FullOutput, TourActions) {
    let roots = roots();
    let mut actions = TourActions::default();
    let out = ctx.run(raw_input_at(SCREEN, events, time), |ctx| {
        actions = tour.ui(ctx, &roots, HOTKEY, query);
    });
    (out, actions)
}

/// [`pass`] with `spot` marked at `rect`, as the widget it names would mark
/// itself while laying out.
fn marked_pass(
    ctx: &egui::Context,
    tour: &mut Tutorial,
    spot: Spot,
    rect: egui::Rect,
    time: f64,
) -> egui::FullOutput {
    let roots = roots();
    ctx.run(raw_input_at(SCREEN, Vec::new(), time), |ctx| {
        crate::spotlight::set_active(ctx, true);
        crate::spotlight::mark(ctx, spot, rect);
        tour.ui(ctx, &roots, HOTKEY, "");
    })
}

/// Eight passes a quarter second apart from `from`, the last returned:
/// egui's own work (sizing, placing and fading in the window) is over by then.
fn settle(ctx: &egui::Context, tour: &mut Tutorial, from: f64) -> egui::FullOutput {
    (0..8)
        .map(|n| pass(ctx, tour, Vec::new(), from + f64::from(n) * 0.25).0)
        .last()
        .expect("passes ran")
}

fn merge(a: TourActions, b: TourActions) -> TourActions {
    TourActions {
        dismissed: a.dismissed || b.dismissed,
        goto_tab: b.goto_tab.or(a.goto_tab),
        set_query: b.set_query.or(a.set_query),
        focus_search: a.focus_search || b.focus_search,
        set_scale: b.set_scale.or(a.set_scale),
        set_hotkey: b.set_hotkey.or(a.set_hotkey),
    }
}

/// Two passes: an `egui::Window` is measured on its first frame and only
/// placed on the next. The app acts on what every pass returns, so the
/// caller sees both merged.
fn frame(
    ctx: &egui::Context,
    tour: &mut Tutorial,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, TourActions) {
    let (_, first) = pass(ctx, tour, Vec::new(), 0.0);
    let (out, second) = pass(ctx, tour, events, 0.0);
    (out, merge(first, second))
}

#[test]
fn every_page_paints_its_own_title_and_body() {
    for (page, spec) in PAGES.iter().enumerate() {
        let ctx = crate::test_ui::ctx();
        let mut tour = at(page);
        let (out, _) = frame(&ctx, &mut tour, Vec::new());
        let painted = painted_text(&out);
        assert!(
            painted.iter().any(|t| t == spec.title),
            "page {page} painted no title: {painted:?}"
        );
        assert!(
            !paragraphs(spec, &roots()).is_empty(),
            "page {page} has nothing to say"
        );
        assert!(
            painted
                .iter()
                .any(|t| t == &format!("{} of {}", page + 1, PAGES.len())),
            "page {page} did not say where it is: {painted:?}"
        );
        // The brackets are markup. Painting one means a keyword was not
        // recognized, and it is the reader who finds out.
        for text in &painted {
            assert!(
                !text.contains('[') && !text.contains(']'),
                "page {page} painted its markup: {text:?}"
            );
        }
        crate::test_ui::assert_no_tofu(&ctx, &out);
    }
}

/// The keyword-to-spot pairing is positional, so a page that adds a keyword
/// without a spot (or the reverse) silently starts coloring the wrong things.
#[test]
fn every_keyword_has_a_spot_to_point_at() {
    for (page, spec) in PAGES.iter().enumerate() {
        let prose = paragraphs(spec, &roots());
        let keywords: Vec<&str> = prose
            .iter()
            .flat_map(|p| runs(p))
            .filter(|(_, keyword)| *keyword)
            .map(|(run, _)| run)
            .collect();
        assert_eq!(
            keywords.len(),
            spec.spots.len(),
            "page {page} ({}) highlights {keywords:?} but points at {:?}",
            spec.title,
            spec.spots
        );
    }
}

#[test]
fn brackets_mark_keywords_and_survive_being_unbalanced() {
    assert_eq!(runs("plain text"), vec![("plain text", false)]);
    assert_eq!(
        runs("add them [here]."),
        vec![("add them ", false), ("here", true), (".", false)]
    );
    assert_eq!(
        runs("the [a] and the [b]"),
        vec![
            ("the ", false),
            ("a", true),
            (" and the ", false),
            ("b", true),
        ]
    );
    // Nothing to close it: prose, not markup, and certainly not a panic.
    assert_eq!(runs("a [ b"), vec![("a [ b", false)]);
    assert_eq!(runs("a ] b"), vec![("a ] b", false)]);
    assert_eq!(runs(""), Vec::new());
}

/// The point of the whole exercise: the word and the widget it names are the
/// same color, and different words are different colors.
#[test]
fn each_keyword_is_painted_in_the_color_of_the_spot_it_names() {
    let ctx = crate::test_ui::ctx();
    let mut tour = at(page_titled("Search: Input"));
    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    let dark_mode = ctx.style().visuals.dark_mode;
    let spans = painted_spans(&out);

    for (n, keyword) in ["search bar", "?"].into_iter().enumerate() {
        let want = accent(n, dark_mode);
        assert!(
            spans.iter().any(|(t, c)| t == keyword && *c == want),
            "{keyword:?} is not painted in {want:?}: {spans:?}"
        );
    }
    assert_ne!(
        accent(0, dark_mode),
        accent(1, dark_mode),
        "two keywords on one page must not share a color"
    );
}

/// A page that points at a widget rings it and tints its keyword once, then
/// waits for input. The two used to pulse, asking for a frame every 50 ms for
/// as long as the tour was up, which a software-rendered desktop pays for in
/// CPU while nothing on screen needs to change.
#[test]
fn a_settled_tour_page_asks_for_no_frames() {
    let ctx = crate::test_ui::ctx();
    let mut tour = entering(page_titled("The status bar"));
    let target = egui::Rect::from_min_size(egui::pos2(0.0, 660.0), egui::vec2(1000.0, 24.0));
    let out = (0..8)
        .map(|n| {
            marked_pass(
                &ctx,
                &mut tour,
                Spot::StatusBar,
                target,
                f64::from(n) * 0.25,
            )
        })
        .last()
        .expect("passes ran");

    // Still lit: settled, not switched off.
    assert!(
        painted_rects(&out)
            .into_iter()
            .any(|r| r.stroke.width > 0.0 && r.rect.contains_rect(target)),
        "the settled page stopped ringing its widget"
    );
    assert!(
        crate::test_ui::painted_backgrounds(&out)
            .iter()
            .any(|(text, _)| text == "status bar"),
        "the settled page stopped tinting its keyword"
    );
    assert_eq!(
        repaint_delay(&out),
        Duration::MAX,
        "a settled page repaints"
    );
}

/// The tab a page switches to is drawn, and the widgets its rings point at
/// mark themselves, only on the frame after its arrival, and no input is
/// coming to bring that frame about. One frame, though, not a stream.
#[test]
fn entering_a_page_requests_one_frame() {
    let ctx = crate::test_ui::ctx();
    let duplicates = PAGES
        .iter()
        .position(|p| p.tab == Tab::Duplicates)
        .expect("the duplicates page");
    let mut tour = at(duplicates);
    let out = settle(&ctx, &mut tour, 0.0);
    assert_eq!(repaint_delay(&out), Duration::MAX, "the page never settled");

    // Arriving again on the same page, so the window keeps its size and
    // nothing of egui's own asks for a frame.
    tour.entered_page = None;
    let (out, actions) = pass(&ctx, &mut tour, Vec::new(), 3.0);
    assert_eq!(actions.goto_tab, Some(Tab::Duplicates));
    assert_eq!(
        repaint_delay(&out),
        Duration::ZERO,
        "the arrival waits for input to be drawn"
    );
    let out = settle(&ctx, &mut tour, 3.25);
    assert_eq!(
        repaint_delay(&out),
        Duration::MAX,
        "the page went on asking after its arrival"
    );
}

/// The typing page asks for a frame per character, since nothing else will
/// type the next one, and stops asking once the query is typed.
#[test]
fn a_typing_page_repaints_only_until_typed() {
    let input = PAGES
        .iter()
        .position(|p| p.type_query.is_some())
        .expect("a page that types");
    let chars = PAGES[input]
        .type_query
        .expect("checked above")
        .chars()
        .count();
    let ctx = crate::test_ui::ctx();
    // Settled first, so any frame asked for below is the typing's.
    let mut tour = at(input);
    let out = settle(&ctx, &mut tour, 0.0);
    assert_eq!(repaint_delay(&out), Duration::MAX, "the page never settled");

    tour.entered_page = None;
    let start = 3.0;
    let mut time = start;
    loop {
        let (out, _) = pass(&ctx, &mut tour, Vec::new(), time);
        let typed = tour.typing.as_ref().expect("the page is typing").emitted;
        if typed == chars {
            assert_eq!(
                repaint_delay(&out),
                Duration::MAX,
                "still asking for frames once the query is typed"
            );
            break;
        }
        assert!(
            repaint_delay(&out) <= Duration::from_secs_f64(TYPE_INTERVAL),
            "{typed} of {chars} typed, and no frame is coming for the next"
        );
        time += TYPE_INTERVAL / 2.0;
        assert!(
            time < start + TYPE_INTERVAL * (chars as f64 + 4.0),
            "the typing never finished"
        );
    }
    let (out, _) = pass(&ctx, &mut tour, Vec::new(), time + 1.0);
    assert_eq!(
        repaint_delay(&out),
        Duration::MAX,
        "the typed page repaints"
    );
}

/// A spot nothing marked this pass (a hidden column, another tab) is not
/// worth painting a ring in the middle of nowhere for.
#[test]
fn an_unmarked_spot_is_not_ringed() {
    let ctx = crate::test_ui::ctx();
    let mut tour = at(page_titled("The status bar"));
    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    let dark_mode = ctx.style().visuals.dark_mode;
    let ring = accent(0, dark_mode);
    assert!(
        !painted_rects(&out)
            .into_iter()
            .any(|r| r.stroke.color.to_opaque() == ring.to_opaque() && r.stroke.width > 0.0),
        "something was ringed with nothing to ring"
    );
}

/// The page carrying `extra`, which every test about one of them wants.
fn page_with(extra: Extra) -> usize {
    PAGES
        .iter()
        .position(|p| p.extra == Some(extra))
        .unwrap_or_else(|| panic!("no page carries {extra:?}"))
}

/// A press, a move and a release, one frame each: a slider only follows a
/// pointer that is already down, so a drag cannot be squeezed into one pass.
fn drag(
    ctx: &egui::Context,
    tour: &mut Tutorial,
    from: egui::Pos2,
    to: egui::Pos2,
) -> [TourActions; 3] {
    let primary = egui::PointerButton::Primary;
    let press = vec![egui::Event::PointerMoved(from), button(from, primary, true)];
    let (_, press) = pass(ctx, tour, press, 1.0);
    let (_, moved) = pass(ctx, tour, vec![egui::Event::PointerMoved(to)], 1.1);
    let (_, release) = pass(ctx, tour, vec![button(to, primary, false)], 1.2);
    [press, moved, release]
}

/// The whole point of putting it on the first page: someone who cannot read
/// the window can fix that without finding the Settings tab first. Staged
/// until Apply: applying mid-drag would rescale the slider under the
/// pointer, and the handle would chase its own tail.
#[test]
fn the_welcome_page_slider_applies_only_on_its_button() {
    let ctx = crate::test_ui::ctx();
    let scale_page = page_with(Extra::Scale);
    let mut tour = at(scale_page);
    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    let label = painted_rect(&out, "UI scale");
    // The rail runs to the right of its label, on the same row.
    let from = egui::pos2(label.right() + 30.0, label.center().y);
    let [press, moved, release] = drag(&ctx, &mut tour, from, from + egui::vec2(120.0, 0.0));
    for (what, actions) in [("press", &press), ("move", &moved), ("release", &release)] {
        assert_eq!(
            actions.set_scale, None,
            "the {what} applied the scale without Apply being clicked"
        );
    }
    let staged = tour.staged_scale.expect("the drag staged nothing");
    assert!(
        crate::app::SCALE_RANGE.contains(&staged),
        "{staged} is outside the range the slider offers"
    );
    assert_ne!(staged, 1.0, "the drag did not move the value");

    // The staged value survives idle frames, then Apply hands it over once.
    let (out, quiet) = pass(&ctx, &mut tour, Vec::new(), 2.0);
    assert_eq!(quiet.set_scale, None);
    assert_eq!(tour.staged_scale, Some(staged));
    let apply = painted_rect(&out, "Apply");
    let (_, applied) = pass(&ctx, &mut tour, click_at(apply.center()), 2.1);
    assert_eq!(
        applied.set_scale,
        Some(staged),
        "Apply did not hand the staged value over"
    );
    assert_eq!(tour.staged_scale, None, "Apply left the value staged");
}

/// The slider shows the size the window is already at — the config's, or
/// whatever Ctrl +/- has done to it since — rather than offering a value
/// that is not the user's.
#[test]
fn the_slider_starts_at_the_current_zoom() {
    let ctx = crate::test_ui::ctx();
    ctx.set_zoom_factor(1.4);
    let mut tour = at(page_with(Extra::Scale));
    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    let painted = painted_text(&out);
    assert!(
        painted.iter().any(|t| t == "1.40"),
        "the slider does not read back a 1.4 zoom: {painted:?}"
    );
}

/// A zoom between two steps of the slider is not a choice waiting for Apply.
#[test]
fn drawing_the_slider_stages_nothing() {
    let ctx = crate::test_ui::ctx();
    ctx.set_zoom_factor(1.33);
    let mut tour = at(page_with(Extra::Scale));
    let out = settle(&ctx, &mut tour, 0.0);
    assert_eq!(tour.staged_scale, None);
    let painted = painted_text(&out);
    assert!(painted.iter().any(|t| t == "1.33"), "{painted:?}");
}

/// The slider belongs to its page: on every other one the tour is prose and
/// a footer, and a stray control would be pointing at nothing.
#[test]
fn only_the_welcome_page_offers_the_slider() {
    let ctx = crate::test_ui::ctx();
    for (page, spec) in PAGES.iter().enumerate() {
        if page == page_with(Extra::Scale) {
            continue;
        }
        let mut tour = at(page);
        let (out, _) = frame(&ctx, &mut tour, Vec::new());
        assert!(
            !painted_text(&out).iter().any(|t| t == "UI scale"),
            "page {page} ({}) also carries the scale slider",
            spec.title
        );
    }
}

/// The command has to be the one that would actually work: a wrong one is
/// worse than none, because the key it is bound to fails silently.
#[test]
fn the_shortcut_page_offers_the_command_to_bind() {
    let ctx = crate::test_ui::ctx();
    let mut tour = at(page_with(Extra::Shortcut));
    let (out, actions) = frame(&ctx, &mut tour, Vec::new());
    let want = format!("{} --toggle", crate::activate::command_name());
    assert!(
        painted_text(&out).contains(&want),
        "the page does not show {want:?}: {:?}",
        painted_text(&out)
    );
    assert!(
        actions.set_hotkey.is_none(),
        "nothing was pressed, but the tour asked to rebind the shortcut"
    );
    // The command is a full path when the app is not installed (this test
    // binary's own, which is as long as it gets). It has to wrap inside the
    // window rather than decide how wide the window is.
    let width = window_rect(&ctx).width();
    assert!(
        width <= 560.0,
        "the command ({} points long) stretched the window to {width}",
        want.len()
    );

    // Copy hands over the same string, verbatim.
    let copy = crate::test_ui::painted_text_center(&out, "Copy").expect("a Copy button");
    let (out, _) = pass(&ctx, &mut tour, click_at(copy), 1.0);
    let copied: Vec<&String> = out
        .platform_output
        .commands
        .iter()
        .filter_map(|c| match c {
            egui::OutputCommand::CopyText(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(copied, [&want], "Copy put something else on the clipboard");
}

/// The other half of the page: the same button the Settings tab uses to
/// claim a key while QuickSearch is running, acting the moment it is pressed,
/// since the tour has no Apply to wait for.
#[test]
fn the_shortcut_page_rebinds_the_shortcut_it_shows() {
    let ctx = crate::test_ui::ctx();
    let mut tour = at(page_with(Extra::Shortcut));
    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    // The button carries the shortcut in force, which is what the app passed.
    let button = crate::test_ui::painted_text_center(&out, HOTKEY)
        .expect("the shortcut button shows the shortcut in force");

    // Armed by a click, and it says so rather than looking unchanged. The
    // label is chosen before the click is known, so the next frame is the
    // one that shows it.
    let (_, actions) = pass(&ctx, &mut tour, click_at(button), 1.0);
    assert!(tour.capturing_hotkey, "the click did not arm the capture");
    assert!(
        actions.set_hotkey.is_none(),
        "armed, but nothing pressed yet"
    );
    let (out, _) = pass(&ctx, &mut tour, Vec::new(), 1.05);
    assert!(
        painted_text(&out)
            .iter()
            .any(|t| t.contains("Press a key combination")),
        "nothing says the tour is waiting for keys: {:?}",
        painted_text(&out)
    );

    // And the combination pressed next is the one handed back.
    let press = key_press(egui::Key::J, egui::Modifiers::CTRL | egui::Modifiers::ALT);
    let (_, actions) = pass(&ctx, &mut tour, press, 1.1);
    assert_eq!(actions.set_hotkey.as_deref(), Some("Ctrl+Alt+J"));
    assert!(
        !tour.capturing_hotkey,
        "the capture stayed armed after taking a shortcut"
    );

    // The value comes from the app, so on the next frame — with the config
    // not yet updated in this test — the tour asks for nothing further.
    let (_, actions) = pass(&ctx, &mut tour, Vec::new(), 1.2);
    assert_eq!(actions.set_hotkey, None, "it asked twice for one press");
}

/// The page a first-time user reads is not the place for egui's smallest
/// text: the notes are 2 points up on `hint`, and this is what says so.
#[test]
fn the_notes_read_larger_than_the_page_counter() {
    let ctx = crate::test_ui::ctx();
    // No spots, so no keywords: the body is painted as it is written, and a
    // paragraph can be looked up by the string in the table.
    let page = PAGES
        .iter()
        .position(|p| p.pointer.is_some() && p.spots.is_empty() && !p.body.is_empty())
        .expect("a page with a note and plain prose");
    let mut tour = at(page);
    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    let sizes = crate::test_ui::painted_sizes(&out);
    let counter = format!("{} of {}", page + 1, PAGES.len());
    let size_of = |needle: &str| {
        sizes
            .iter()
            .find(|(text, _)| text == needle)
            .unwrap_or_else(|| panic!("{needle:?} was not painted: {sizes:?}"))
            .1
    };
    let note = size_of(PAGES[page].pointer.expect("checked above"));
    let counter = size_of(&counter);
    assert!(
        note > counter,
        "the note is {note} against the footer's {counter}"
    );
    let body = size_of(PAGES[page].body[0]);
    assert!(
        note < body,
        "the note is {note}, no smaller than the body's {body}, so it stops \
         reading as an aside"
    );
}

/// The machine's real home, which is what a default install indexes.
#[test]
fn the_folders_page_names_the_home_folder() {
    let home = quicksearch_core::platform::home_dir()
        .expect("a home directory")
        .to_string_lossy()
        .into_owned();
    let line = folders_line(std::slice::from_ref(&home));
    assert!(
        line.contains(&home),
        "{line:?} does not name the home folder"
    );
    assert!(line.contains("[here]"), "{line:?} points nowhere");
    // A trailing separator in the config is the same folder.
    assert_eq!(folders_line(&[format!("{home}/")]), line);
}

/// Anything else: say what is actually indexed rather than claim home is.
#[test]
fn the_folders_page_names_other_folders_as_they_are() {
    let line = folders_line(&[ROOT.to_string()]);
    assert!(line.contains(ROOT), "{line:?} does not name the root");
    assert!(line.contains("[here]"), "{line:?} points nowhere");
}

/// Nothing indexed at all, which a reopened tour can find.
#[test]
fn the_folders_page_with_nothing_indexed_still_points_at_the_list() {
    let line = folders_line(&[]);
    assert!(line.contains("[here]"), "{line:?} points nowhere");
}

#[test]
fn the_folders_page_paints_the_configured_folder() {
    let page = PAGES
        .iter()
        .position(|p| p.lead.is_some())
        .expect("the folders page");
    let ctx = crate::test_ui::ctx();
    let mut tour = at(page);
    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    let painted = painted_text(&out);
    assert!(
        painted.iter().any(|t| t.contains(ROOT)),
        "the page does not name the folder that is indexed: {painted:?}"
    );
}

/// The last page sends the reader to a button; that button has to still be
/// called that.
#[test]
fn the_last_page_names_the_help_tab_button() {
    let ctx = crate::test_ui::ctx();
    let out = run_panel(&ctx, SCREEN, Vec::new(), |ui| {
        crate::help_tab::ui(ui);
    });
    let buttons = painted_text(&out);
    let last = PAGES.last().expect("pages");
    let prose = paragraphs(last, &roots()).join(" ");
    assert!(
        buttons
            .iter()
            .any(|label| prose.contains(label.as_str())
                && label.to_lowercase().contains("introduction")),
        "the last page does not quote the Help tab's button: {prose:?} vs {buttons:?}"
    );
}

/// Entering a page moves to the tab it is about, once. Repeating it every
/// frame would drag back a user who clicked somewhere else mid-page.
#[test]
fn a_page_asks_for_its_tab_once_on_arrival() {
    let ctx = crate::test_ui::ctx();
    let duplicates = PAGES
        .iter()
        .position(|p| p.tab == Tab::Duplicates)
        .expect("the duplicates page");
    let mut tour = entering(duplicates);

    let (_, actions) = pass(&ctx, &mut tour, Vec::new(), 0.0);
    assert_eq!(actions.goto_tab, Some(Tab::Duplicates));
    // The second pass is also where the window, measured on the first, is
    // finally placed and its buttons painted.
    let (out, actions) = pass(&ctx, &mut tour, Vec::new(), 0.1);
    assert_eq!(actions.goto_tab, None, "asked twice for one page");

    // Next, then Back: arriving again asks again, or the tour walks forward
    // into a page whose subject is not on screen.
    let next = crate::test_ui::painted_text_center(&out, "Next").expect("a Next button");
    let (_, actions) = pass(&ctx, &mut tour, click_at(next), 0.2);
    assert_eq!(tour.page, duplicates + 1);
    assert_eq!(actions.goto_tab, None, "the click frame is still this page");
    let (out, actions) = pass(&ctx, &mut tour, Vec::new(), 0.3);
    assert_eq!(actions.goto_tab, Some(PAGES[duplicates + 1].tab));

    let back = crate::test_ui::painted_text_center(&out, "Back").expect("a Back button");
    pass(&ctx, &mut tour, click_at(back), 0.4);
    let (_, actions) = pass(&ctx, &mut tour, Vec::new(), 0.5);
    assert_eq!(tour.page, duplicates);
    assert_eq!(
        actions.goto_tab,
        Some(Tab::Duplicates),
        "going back re-asks"
    );
}

#[test]
fn the_input_page_types_the_query_one_character_at_a_time() {
    let input = PAGES
        .iter()
        .position(|p| p.type_query.is_some())
        .expect("a page that types");
    let want = PAGES[input].type_query.expect("checked above");
    let ctx = crate::test_ui::ctx();
    let mut tour = entering(input);

    let (_, actions) = pass(&ctx, &mut tour, Vec::new(), 0.0);
    assert_eq!(
        actions.set_query.as_deref(),
        Some(""),
        "typing starts from an empty box"
    );
    assert!(actions.focus_search, "the caret belongs in the box");

    // Sampled far finer than one character per step, so a burst that skipped
    // to the end would show up as a jump.
    let mut seen: Vec<String> = Vec::new();
    let mut time = 0.0;
    while time < TYPE_INTERVAL * (want.chars().count() as f64 + 2.0) {
        time += TYPE_INTERVAL / 3.0;
        let (_, actions) = pass(&ctx, &mut tour, Vec::new(), time);
        if let Some(query) = actions.set_query {
            seen.push(query);
        }
    }

    let expected: Vec<String> = (1..=want.chars().count())
        .map(|n| want.chars().take(n).collect())
        .collect();
    assert_eq!(seen, expected, "not typed one character at a time");

    // And then it stops: `seed` re-arms the debounce, so a page that kept
    // re-sending the finished query would hold the search off forever.
    let (_, actions) = pass(&ctx, &mut tour, Vec::new(), time + 5.0);
    assert_eq!(
        actions.set_query, None,
        "still typing after the last letter"
    );
}

#[test]
fn leaving_the_typing_page_and_returning_types_it_again() {
    let input = PAGES
        .iter()
        .position(|p| p.type_query.is_some())
        .expect("a page that types");
    let ctx = crate::test_ui::ctx();
    let mut tour = entering(input);
    pass(&ctx, &mut tour, Vec::new(), 0.0);
    pass(&ctx, &mut tour, Vec::new(), 10.0);
    assert!(tour.typing.is_some());

    // Off the page and back on.
    tour.page = input + 1;
    pass(&ctx, &mut tour, Vec::new(), 10.1);
    assert!(tour.typing.is_none(), "the typing outlived its page");
    tour.page = input;
    let (_, actions) = pass(&ctx, &mut tour, Vec::new(), 10.2);
    assert_eq!(actions.set_query.as_deref(), Some(""), "it starts over");
}

/// `button` clicked on `page` with `query` in the search box. Every
/// dismissal returns to the Search tab, whatever the box holds.
fn dismiss_holding(page: usize, button: &str, query: &str) -> TourActions {
    let ctx = crate::test_ui::ctx();
    let mut tour = at(page);
    pass_holding(&ctx, &mut tour, Vec::new(), 0.0, query);
    let (out, _) = pass_holding(&ctx, &mut tour, Vec::new(), 0.0, query);
    let pos = crate::test_ui::painted_text_center(&out, button)
        .unwrap_or_else(|| panic!("page {page} offers no {button}"));
    let (_, actions) = pass_holding(&ctx, &mut tour, click_at(pos), 1.0, query);
    assert!(actions.dismissed, "{button} did not dismiss page {page}");
    assert_eq!(actions.goto_tab, Some(Tab::Search));
    actions
}

/// The box is cleared of what the tour typed into it and nothing else: a
/// query the user wrote is theirs, whichever page they leave from.
#[test]
fn dismissing_clears_only_the_query_the_tour_typed() {
    let demo = PAGES
        .iter()
        .find_map(|p| p.type_query)
        .expect("a page that types");
    let last = PAGES.len() - 1;

    // The user's own query, an empty box, and the demonstration typed over:
    // longer than it, or in another case, is no longer the tour's.
    let longer = format!("{demo} report");
    let lower = demo.to_lowercase();
    for query in ["invoice 2024", "", longer.as_str(), lower.as_str()] {
        for (page, button) in [(0, "Skip"), (last, "Skip"), (last, "Finish")] {
            assert_eq!(
                dismiss_holding(page, button, query).set_query,
                None,
                "{button} on page {page} rewrote {query:?}"
            );
        }
    }

    // The demonstration, whole or as far as it got.
    let partial: String = demo.chars().take(5).collect();
    for query in [demo, partial.as_str()] {
        for (page, button) in [(0, "Skip"), (last, "Finish")] {
            assert_eq!(
                dismiss_holding(page, button, query).set_query.as_deref(),
                Some(""),
                "{button} on page {page} left the tour's {query:?} in the box"
            );
        }
    }
}

/// A Skip while the demonstration is still being typed, with a letter due on
/// the very frame of the click: the dismissal decides what the box ends up
/// holding, not the typing.
#[test]
fn skipping_mid_typing_clears_only_the_tour_s_text() {
    let input = PAGES
        .iter()
        .position(|p| p.type_query.is_some())
        .expect("a page that types");
    let demo = PAGES[input].type_query.expect("checked above");
    let so_far: String = demo.chars().take(2).collect();
    for (query, want) in [(so_far.as_str(), Some("")), ("my notes", None)] {
        let ctx = crate::test_ui::ctx();
        let mut tour = entering(input);
        pass(&ctx, &mut tour, Vec::new(), 0.0);
        let (out, _) = pass(&ctx, &mut tour, Vec::new(), 0.0);
        let skip = crate::test_ui::painted_text_center(&out, "Skip").expect("a Skip button");
        // Three letters are due by the click, none emitted yet.
        let time = TYPE_INTERVAL * 3.5;
        let (_, actions) = pass_holding(&ctx, &mut tour, click_at(skip), time, query);
        assert!(actions.dismissed, "Skip did not dismiss the typing page");
        assert_eq!(
            actions.set_query.as_deref(),
            want,
            "Skip over {query:?} mid-typing"
        );
    }
}

/// The window is the one thing on screen that can be in the way of what the
/// tour is pointing at, so it has to be movable.
#[test]
fn the_window_can_be_dragged_out_of_the_way() {
    let ctx = crate::test_ui::ctx();
    let mut tour = at(0);
    let title = PAGES[0].title;

    let (out, _) = frame(&ctx, &mut tour, Vec::new());
    let before = painted_rect(&out, title).min;

    let grab = crate::test_ui::painted_text_center(&out, title).expect("the title bar");
    let delta = egui::vec2(-180.0, -120.0);
    drag(&ctx, &mut tour, grab, grab + delta);
    let (out, _) = pass(&ctx, &mut tour, Vec::new(), 1.3);

    let after = painted_rect(&out, title).min;
    assert!(
        (after - before - delta).length() < 2.0,
        "dragged by {delta:?} but the window went from {before:?} to {after:?}"
    );

    // And it stays there when the page changes, rather than snapping back.
    // Measured on the window itself: the next page is a different width, so
    // where its title starts says nothing about where the window is.
    let dragged_to = window_rect(&ctx).center();
    let next = crate::test_ui::painted_text_center(&out, "Next").expect("a Next button");
    pass(&ctx, &mut tour, click_at(next), 1.4);
    pass(&ctx, &mut tour, Vec::new(), 1.5);
    let now = window_rect(&ctx).center();
    assert!(
        (now - dragged_to).length() < 2.0,
        "the next page put the window back at {now:?}, not {dragged_to:?}"
    );
}

/// The y of the footer row, probed down the middle column (only Skip
/// occupies it): wrapped text height moves the row from page to page.
fn footer_y(ctx: &egui::Context, page: usize) -> f32 {
    for y in (100..650).step_by(2) {
        let mut t = at(page);
        let (_, actions) = frame(ctx, &mut t, click_at(egui::pos2(500.0, y as f32)));
        if actions.dismissed {
            return y as f32;
        }
    }
    panic!("no Skip button down the middle of page {page}");
}

/// The stretch of x one button answers a click on.
#[derive(Debug, Clone, Copy)]
struct Span {
    lo: f32,
    hi: f32,
}

impl Span {
    fn width(&self) -> f32 {
        self.hi - self.lo
    }
}

/// A middle page with no control of its own: `footer_spans` clicks every x
/// across a row, and a page carrying buttons or a slider is a page where a
/// probe can hit something other than what it came for.
fn plain_middle_page() -> usize {
    PAGES
        .iter()
        .enumerate()
        .position(|(n, page)| n > 0 && n + 1 < PAGES.len() && page.extra.is_none())
        .expect("a middle page without an extra")
}

/// The three footer buttons, found by what clicking each one does. Must
/// run on a middle page: on the last, Finish and Skip both dismiss
/// without moving; on the first, Back is disabled.
fn footer_spans(ctx: &egui::Context, page: usize) -> [Option<Span>; 3] {
    assert!(page > 0 && page + 1 < PAGES.len(), "probe a middle page");
    let y = footer_y(ctx, page);
    let mut spans: [Option<Span>; 3] = [None; 3];
    for x in 150..850 {
        let mut t = at(page);
        let (_, actions) = frame(ctx, &mut t, click_at(egui::pos2(x as f32, y)));
        let x = x as f32;
        let which = if actions.dismissed {
            1 // Skip
        } else if t.page + 1 == page {
            0 // Back
        } else if t.page == page + 1 {
            2 // Next
        } else {
            continue;
        };
        match &mut spans[which] {
            Some(span) => span.hi = x,
            slot => *slot = Some(Span { lo: x, hi: x }),
        }
    }
    spans
}

/// `Ui::columns` lays a column out justified, so a button dropped
/// straight into one comes out as wide as the whole third.
#[test]
fn the_footer_runs_back_then_skip_then_next_at_the_same_size() {
    let ctx = crate::test_ui::ctx();
    let [back, skip, next] = footer_spans(&ctx, plain_middle_page());
    let back = back.expect("no Back button in the footer");
    let skip = skip.expect("no Skip button in the footer");
    let next = next.expect("no Next button in the footer");
    assert!(
        back.lo < skip.lo,
        "Back ({back:?}) is not left of Skip ({skip:?})"
    );
    assert!(
        skip.lo < next.lo,
        "Skip ({skip:?}) is not left of Next ({next:?})"
    );

    assert!(
        (back.width() - next.width()).abs() <= 2.0,
        "Back is {} wide against Next's {}",
        back.width(),
        next.width()
    );
    // A stretched button fills its third, which no four-letter label does.
    assert!(
        back.width() < 80.0,
        "Back is stretched to {} points",
        back.width()
    );
}

#[test]
fn the_first_page_cannot_go_back() {
    let ctx = crate::test_ui::ctx();
    let y = footer_y(&ctx, 0);
    for x in (150..850).step_by(4) {
        let mut t = at(0);
        let _ = frame(&ctx, &mut t, click_at(egui::pos2(x as f32, y)));
        assert!(
            t.page == 0 || t.page == 1,
            "clicking x={x} left page {}",
            t.page
        );
    }
}

/// Skip is on every page; Finish only on the last, where it replaces Next.
#[test]
fn skip_and_finish_both_dismiss() {
    for (page, button) in [(0, "Skip"), (PAGES.len() - 1, "Finish")] {
        let ctx = crate::test_ui::ctx();
        let mut tour = at(page);
        let (out, _) = frame(&ctx, &mut tour, Vec::new());
        let pos = crate::test_ui::painted_text_center(&out, button)
            .unwrap_or_else(|| panic!("page {page} offers no {button}"));
        let (_, actions) = pass(&ctx, &mut tour, click_at(pos), 1.0);
        assert!(actions.dismissed, "{button} did not dismiss page {page}");
    }
}

/// The window is measured on its first frame, when the viewport may not have
/// its final size, so a position picked once can be picked against the wrong
/// screen. Until the user drags it, it belongs in the middle of whatever the
/// window currently is.
#[test]
fn the_window_centers_itself_on_the_window_it_is_in() {
    let ctx = crate::test_ui::ctx();
    let mut tour = at(0);
    let roots = roots();
    let mut run = |size: egui::Vec2| {
        let _ = ctx.run(raw_input_at(size, Vec::new(), 0.0), |ctx| {
            tour.ui(ctx, &roots, HOTKEY, "");
        });
        (
            window_rect(&ctx).center(),
            egui::Rect::from_min_size(egui::Pos2::ZERO, size).center(),
        )
    };

    // Measured against a viewport it never sees again.
    run(egui::vec2(1920.0, 1080.0));
    for _ in 0..3 {
        let (window, screen) = run(SCREEN);
        assert!(
            (window - screen).length() < 2.0,
            "the window sits at {window:?} in a screen centered on {screen:?}"
        );
    }
}
