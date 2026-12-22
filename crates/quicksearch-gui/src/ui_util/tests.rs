use super::{
    dir_ignore_pattern, drag_value, grow_balanced, ignore_pattern_valid, middle_elide, palette,
    pattern_border, pattern_hint, progress_bar, spinner, wipe_mesh, Cow, IgnoreSet, WIPE_BAND_MIN,
};
use crate::test_ui::{click_at, key_press, repaint_delay, run_panel, with_ui};
use std::time::Duration;

fn body_font(ui: &egui::Ui) -> egui::FontId {
    egui::TextStyle::Body.resolve(ui.style())
}

const DEEP: &str = "/media/shared/QuickSearch/crates/quicksearch-gui/src/search_tab.rs";

#[test]
fn text_that_fits_comes_back_untouched() {
    with_ui(|ui| {
        let font = body_font(ui);
        let out = middle_elide(ui, DEEP, 10_000.0, &font);
        assert!(matches!(out, Cow::Borrowed(_)), "borrowed when it fits");
        assert_eq!(out, DEEP);
        assert!(matches!(middle_elide(ui, "", 0.0, &font), Cow::Borrowed(_)));
    });
}

#[test]
fn eliding_keeps_both_ends_and_cuts_once() {
    with_ui(|ui| {
        let out = middle_elide(ui, DEEP, 200.0, &body_font(ui));
        assert!(matches!(out, Cow::Owned(_)), "{out}");
        assert_eq!(out.matches('…').count(), 1, "{out}");
        let (head, tail) = out.split_once('…').expect("one ellipsis");
        assert!(
            !head.is_empty() && !tail.is_empty(),
            "both ends survive: {out}"
        );
        assert!(DEEP.starts_with(head), "{out}");
        assert!(DEEP.ends_with(tail), "{out}");
        assert!(
            tail.ends_with("search_tab.rs"),
            "the filename survives: {out}"
        );
    });
}

/// The load-bearing property: a result wider than the budget would be elided
/// a *second* time by egui, painting two ellipses.
#[test]
fn the_result_fits_the_budget_it_was_given() {
    with_ui(|ui| {
        let font = body_font(ui);
        for width in [40.0f32, 60.0, 121.5, 200.0, 337.5, 480.0] {
            let out = middle_elide(ui, DEEP, width, &font);
            let painted = ui.fonts(|f| {
                f.layout_no_wrap(out.to_string(), font.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            });
            assert!(
                painted <= width,
                "at {width}: {out:?} lays out at {painted}"
            );
        }
    });
}

#[test]
fn degenerate_widths_never_panic() {
    with_ui(|ui| {
        let font = body_font(ui);
        for width in [f32::NEG_INFINITY, -50.0, 0.0] {
            assert_eq!(middle_elide(ui, DEEP, width, &font), "…", "at {width}");
        }
    });
}

#[test]
fn multi_byte_paths_split_on_character_boundaries() {
    with_ui(|ui| {
        let font = body_font(ui);
        let path = "/srv/données/日本語/архив/файл-très-long.txt";
        for width in [30.0f32, 55.0, 90.0, 140.0, 210.0, 400.0] {
            let out = middle_elide(ui, path, width, &font);
            let (head, tail) = out.split_once('…').unwrap_or((out.as_ref(), ""));
            assert!(path.starts_with(head), "at {width}: {out}");
            assert!(path.ends_with(tail), "at {width}: {out}");
        }
    });
}

/// Unit-width characters on both sides: the sides alternate, the left first,
/// until the next character would pass the budget.
#[test]
fn the_sides_grow_in_turn_from_the_left() {
    let endless = |_: usize, _: usize| (Some('a'), Some('b'));
    assert_eq!(grow_balanced(5.0, 0.0, |_| 1.0, endless), (3, 2));
    // What is already spent between the ends comes off the budget.
    assert_eq!(grow_balanced(5.0, 2.0, |_| 1.0, endless), (2, 1));
    assert_eq!(grow_balanced(0.5, 0.0, |_| 1.0, endless), (0, 0));
}

/// A side that runs out, or whose next character does not fit, hands its
/// turns to the other.
#[test]
fn a_blocked_side_yields_to_the_other() {
    let left_ends_after_one = |l: usize, _: usize| ((l < 1).then_some('a'), Some('b'));
    assert_eq!(
        grow_balanced(4.0, 0.0, |_| 1.0, left_ends_after_one),
        (1, 3)
    );
    // A wide character on the left stops it; the narrow right keeps going.
    let width = |c: char| if c == 'W' { 10.0 } else { 1.0 };
    let wide_left = |_: usize, _: usize| (Some('W'), Some('i'));
    assert_eq!(grow_balanced(4.0, 0.0, width, wide_left), (0, 4));
    // Byte counts, not characters.
    let multibyte = |_: usize, _: usize| (Some('é'), Some('日'));
    assert_eq!(grow_balanced(2.0, 0.0, |_| 1.0, multibyte), (2, 3));
}

/// The trap behind "my ignore filters don't work": ".jpg" is an exact name.
#[test]
fn extension_like_patterns_get_a_hint() {
    let hint = pattern_hint(".jpg").expect("hint for .jpg");
    assert!(hint.contains("*.jpg"), "{}", hint);
    assert!(hint.contains("exactly"), "{}", hint);

    assert!(pattern_hint(".git").is_some());
    assert!(pattern_hint("  .venv  ").is_some(), "trimmed first");

    let targz = pattern_hint(".tar.gz").expect("hint for .tar.gz");
    assert!(targz.contains("*.tar.gz"), "{}", targz);
}

#[test]
fn working_patterns_get_no_hint() {
    for p in [
        "*.jpg",        // the fixed spelling itself
        "node_modules", // plain name
        ".hidden*",     // wildcard: the author knows about globs
        ".[jJ]pg",      // character class counts as a wildcard
        ".git/",        // separator: a path pattern
        r".git\",       // …either flavor
        ".",            // too short to be an extension
        "",
        "   ",
        "D:/",  // working drive-root spelling
        r"D:\", // …either flavor
        "cache-??",
    ] {
        assert_eq!(pattern_hint(p), None, "hinted on {:?}", p);
    }
}

#[test]
fn bare_drive_letters_get_a_hint() {
    let hint = pattern_hint("D:").expect("hint for D:");
    assert!(hint.contains("D:\\"), "{}", hint);
    assert!(pattern_hint("d:").is_some(), "case does not matter");
    assert_eq!(pattern_hint("DD:"), None, "not a drive letter");
    assert_eq!(pattern_hint("4:"), None, "not a drive letter");
}

#[test]
fn blank_patterns_are_invalid() {
    // IgnoreSet::compile would silently skip all of these.
    assert!(!ignore_pattern_valid(""));
    assert!(!ignore_pattern_valid("   "));
    assert!(!ignore_pattern_valid("/"));
    assert!(!ignore_pattern_valid("\\"));
    assert!(!ignore_pattern_valid("  //  "));
}

#[test]
fn malformed_globs_are_invalid() {
    assert!(!ignore_pattern_valid("["));
    assert!(!ignore_pattern_valid("foo[")); // unclosed character class
}

#[test]
fn usual_patterns_are_valid() {
    assert!(ignore_pattern_valid("*.tmp")); // extension
    assert!(ignore_pattern_valid("node_modules")); // name
    assert!(ignore_pattern_valid("Thumbs.db"));
    assert!(ignore_pattern_valid("/home/x/docs/*")); // directory
    assert!(ignore_pattern_valid("C:\\Windows\\Temp\\*"));
    assert!(ignore_pattern_valid("cache-??")); // wildcards
}

/// A folder named like a character class matches only itself, not the
/// folders its brackets would reach unescaped.
#[test]
fn dir_ignore_pattern_escapes_glob_syntax() {
    use std::path::Path;
    let under = |dir: &str| IgnoreSet::compile(&[dir_ignore_pattern(Path::new(dir))]).unwrap();
    let flac = under("/m/Music [FLAC]");
    assert!(flac.matches_path(Path::new("/m/Music [FLAC]/x.flac")));
    assert!(!flac.matches_path(Path::new("/m/Music F/x.flac")));
    let star = under("/m/a*b");
    assert!(star.matches_path(Path::new("/m/a*b/x")));
    assert!(!star.matches_path(Path::new("/m/aXb/x")));
    #[cfg(unix)]
    {
        let slash = under(r"/m/back\slash");
        assert!(slash.matches_path(Path::new(r"/m/back\slash/x")));
        assert!(!slash.matches_path(Path::new("/m/backslash/x")));
    }
    #[cfg(windows)]
    {
        assert_eq!(dir_ignore_pattern(Path::new(r"C:\")), r"C:\*");
        assert_eq!(
            dir_ignore_pattern(Path::new(r"D:\Music [FLAC]")),
            r"D:\Music [[]FLAC[]]\*"
        );
        assert!(under(r"C:\").matches_path(Path::new(r"C:\x\y")));
    }
}

#[test]
fn empty_editor_keeps_the_theme_border() {
    for dark in [true, false] {
        assert_eq!(pattern_border("", dark), None);
        assert_eq!(pattern_border("   ", dark), None);
        assert_eq!(pattern_border("\t\n", dark), None);
    }
}

#[test]
fn typed_text_is_judged() {
    for dark in [true, false] {
        let p = palette(dark);
        assert_eq!(pattern_border("*.tmp", dark), Some(p.green));
        assert_eq!(pattern_border("  node_modules  ", dark), Some(p.green));
        assert_eq!(pattern_border("foo[", dark), Some(p.red));
        // Trims away to nothing, unlike a box the user has not filled in.
        assert_eq!(pattern_border("/", dark), Some(p.red));
    }
}

/// egui does not hold the arrow keys to the range itself, and Escape leaves
/// the field without the check that Enter makes.
#[test]
fn arrow_keys_do_not_leave_a_field_s_range() {
    let none = egui::Modifiers::NONE;
    for (start, held) in [(50, 50), (7, 50), (200_000, 100_000)] {
        let ctx = crate::test_ui::ctx();
        let mut value: usize = start;
        let mut field = egui::Rect::NOTHING;
        let mut frame = |events| {
            run_panel(&ctx, egui::vec2(400.0, 200.0), events, |ui| {
                field = ui.add(drag_value(&mut value, 50..=100_000)).rect;
            });
            (field.center(), value)
        };
        let (center, _) = frame(vec![]);
        frame(click_at(center));
        assert_eq!(frame(vec![]).1, start, "focus alone is not an edit");
        frame(key_press(egui::Key::Tab, none));
        assert_eq!(frame(vec![]).1, start, "nor is leaving the field");
        frame(click_at(center));
        frame(vec![]);
        // One press is a quarter of a step, so a frame needs several.
        let presses = vec![key_press(egui::Key::ArrowDown, none); 8].concat();
        assert_eq!(frame(presses).1, held);
        assert_eq!(frame(key_press(egui::Key::Escape, none)).1, held);
    }
}

/// The delay a frame of `draw` asks for, past the first frames, which egui's
/// own layout asks for.
fn settled_delay(draw: impl Fn(&mut egui::Ui)) -> Duration {
    let ctx = crate::test_ui::ctx();
    let frame = || run_panel(&ctx, egui::vec2(400.0, 200.0), vec![], &draw);
    (0..8).for_each(|_| drop(frame()));
    repaint_delay(&frame())
}

/// A bar can stand for as long as a run cannot tell its total, and every
/// frame it asks for paints the whole window.
#[test]
fn a_bar_with_an_unknown_total_asks_for_no_frames() {
    for fraction in [None, Some(0.0), Some(0.5), Some(1.0)] {
        assert_eq!(
            settled_delay(|ui| progress_bar(ui, fraction, 160.0)),
            Duration::MAX,
            "{fraction:?}"
        );
    }
}

/// egui takes the frame it expects to spend off the delay, hence the range.
#[test]
fn a_spinner_asks_for_about_ten_frames_a_second() {
    let delay = settled_delay(|ui| spinner(ui, 16.0));
    assert!(
        (Duration::from_millis(80)..=Duration::from_millis(100)).contains(&delay),
        "{delay:?}"
    );
}

// --- The results wipe ---------------------------------------------------

const SECTION: egui::Rect = egui::Rect {
    min: egui::pos2(10.0, 100.0),
    max: egui::pos2(410.0, 500.0),
};
const FILL: egui::Color32 = egui::Color32::from_rgb(27, 27, 27);

/// Every vertex of `mesh` as (y, alpha), in paint order.
fn ramp(mesh: &egui::Mesh) -> Vec<(f32, u8)> {
    mesh.vertices
        .iter()
        .map(|v| (v.pos.y, v.color.a()))
        .collect()
}

/// The y ranges the mesh's quads cover, merged where they touch.
fn covered_spans(mesh: &egui::Mesh) -> Vec<(f32, f32)> {
    let mut spans: Vec<(f32, f32)> = Vec::new();
    for quad in mesh.vertices.chunks(4) {
        let (top, bottom) = (quad[0].pos.y, quad[3].pos.y);
        match spans.last_mut() {
            Some(last) if (last.1 - top).abs() < 1e-3 => last.1 = bottom,
            _ => spans.push((top, bottom)),
        }
    }
    spans
}

#[test]
fn a_revealed_section_paints_no_scrim() {
    assert!(wipe_mesh(SECTION, 0.0, FILL).is_none());
    assert!(wipe_mesh(SECTION, -0.5, FILL).is_none());
}

#[test]
fn a_degenerate_section_paints_no_scrim() {
    let flat = egui::Rect::from_min_max(egui::pos2(10.0, 100.0), egui::pos2(410.0, 100.0));
    assert!(wipe_mesh(flat, 0.5, FILL).is_none());
    let sliver = egui::Rect::from_min_max(egui::pos2(10.0, 100.0), egui::pos2(10.0, 500.0));
    assert!(wipe_mesh(sliver, 0.5, FILL).is_none());
}

#[test]
fn an_unstarted_wipe_covers_the_whole_section() {
    let mesh = wipe_mesh(SECTION, 1.0, FILL).expect("fully hidden");
    assert!(
        ramp(&mesh).iter().all(|&(_, a)| a == 255),
        "nothing may show through before the reveal starts: {:?}",
        ramp(&mesh)
    );
    assert_eq!(
        covered_spans(&mesh),
        vec![(SECTION.top(), SECTION.bottom())],
        "the quads must tile the section with no gap"
    );
}

#[test]
fn the_scrim_ramps_clear_at_the_top_to_solid_at_the_bottom() {
    let mesh = wipe_mesh(SECTION, 0.5, FILL).expect("mid-travel");
    let ramp = ramp(&mesh);
    assert_eq!(ramp.first().expect("vertices").1, 0, "the top is untouched");
    assert_eq!(ramp.last().expect("vertices").1, 255, "the bottom is gone");
    for pair in ramp.windows(2) {
        assert!(
            pair[1].0 >= pair[0].0 && pair[1].1 >= pair[0].1,
            "vertices run down the section, clear to opaque: {ramp:?}"
        );
    }
    assert_eq!(covered_spans(&mesh).len(), 1, "one contiguous scrim");
}

#[test]
fn less_of_the_section_shows_the_further_the_wipe_is_from_done() {
    // How much of the section's height the scrim swallows: the integral of
    // alpha down it, so a widening gradient counts as well as a solid block.
    let hidden_height = |wipe: f32| {
        let mesh = wipe_mesh(SECTION, wipe, FILL).expect("traveling");
        mesh.vertices
            .chunks(4)
            .map(|quad| {
                let alpha = |v: &egui::epaint::Vertex| v.color.a() as f32 / 255.0;
                (quad[3].pos.y - quad[0].pos.y) * (alpha(&quad[0]) + alpha(&quad[3])) / 2.0
            })
            .sum::<f32>()
    };
    let mut previous = 0.0;
    for step in 1..=10 {
        let hidden = hidden_height(step as f32 / 10.0);
        assert!(
            hidden > previous,
            "each step hides more than the last: {hidden} after {previous}"
        );
        previous = hidden;
    }
    assert!(
        (previous - SECTION.height()).abs() < 0.5,
        "and the section is entirely gone by the end: {previous} of {}",
        SECTION.height()
    );
}

#[test]
fn a_short_section_still_gets_a_gradient() {
    // Two rows tall: the proportional band would read as a hard cut here, so
    // the floor takes over.
    let short = egui::Rect::from_min_max(egui::pos2(10.0, 100.0), egui::pos2(410.0, 130.0));
    let mesh = wipe_mesh(short, 0.5, FILL).expect("mid-travel");
    let gradient = mesh
        .vertices
        .chunks(4)
        .any(|quad| quad[0].color.a() < quad[3].color.a());
    assert!(
        gradient,
        "the edge ramps rather than cutting: {:?}",
        ramp(&mesh)
    );
    let (clear, covered) = super::wipe_edges(short, 0.5);
    assert!(
        (covered - clear - WIPE_BAND_MIN).abs() < 1e-3,
        "the band is held at its floor: {}",
        covered - clear
    );
}
