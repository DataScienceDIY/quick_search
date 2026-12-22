use super::*;

use quicksearch_core::verify::MemberVerdict::{
    DiffersAt, Identical, LengthDiffers, Unreadable as CannotRead,
};

use crate::test_ui::{click_at, painted_text, painted_text_center, two_pass};

const SCREEN: egui::Vec2 = egui::vec2(1000.0, 700.0);

fn modal(state: VerifyState, n: usize) -> VerifyModal {
    VerifyModal {
        paths: (0..n)
            .map(|i| PathBuf::from(format!("/d/copy{i}.bin")))
            .collect(),
        state,
    }
}

/// A reference a megabyte long, so the offsets in the verdicts below have
/// something to be reported "of".
const REFERENCE_LEN: u64 = 4_000_000;

fn report(verdicts: Vec<MemberVerdict>, bytes_read: u64) -> VerifyState {
    VerifyState::Done(Box::new(VerifyReport {
        reference: Some(0),
        reference_len: REFERENCE_LEN,
        verdicts,
        bytes_read,
    }))
}

/// The modal, and whether the frame that painted it closed it.
fn frame(
    ctx: &egui::Context,
    m: &VerifyModal,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, bool) {
    let mut closed = false;
    let out = two_pass(ctx, SCREEN, events, |ctx| closed = verify_modal(ctx, m));
    (out, closed)
}

/// The index's own files are never opened, so one in the group (a row from an
/// older build) is left out of the one list the worker and the modal both
/// take, and every other file keeps its place in it.
#[test]
fn the_index_s_own_files_are_not_verified() {
    let config = Config::default();
    let db = config.resolved_database_path().display().to_string();
    let wal = format!("{db}-wal");
    let listed = ["/d/a.bin", &db, "/d/b.bin", &wal, "/d/c.bin"];
    assert_eq!(
        verifiable(listed.map(String::from).to_vec(), &config),
        ["/d/a.bin", "/d/b.bin", "/d/c.bin"].map(PathBuf::from)
    );
}

#[test]
fn a_run_in_progress_says_what_it_is_doing_and_offers_a_way_out() {
    let ctx = crate::test_ui::ctx();
    let m = modal(
        VerifyState::Running {
            bytes_read: 5 * 1024 * 1024,
            bytes_total: 20 * 1024 * 1024,
        },
        3,
    );
    let painted = painted_text(&frame(&ctx, &m, Vec::new()).0);
    assert!(
        painted.contains(&"Comparing 3 files byte for byte…".to_string()),
        "{painted:?}"
    );
    assert!(
        painted.iter().any(|t| t.contains("5.2 MB of 21.0 MB")),
        "no byte counter: {painted:?}"
    );
    assert!(painted.contains(&"Cancel".to_string()), "{painted:?}");
}

/// Before the worker's first update there is no denominator, so the modal
/// reports what it has rather than dividing by zero.
#[test]
fn a_run_with_no_denominator_yet_still_reports() {
    let ctx = crate::test_ui::ctx();
    let m = modal(
        VerifyState::Running {
            bytes_read: 0,
            bytes_total: 0,
        },
        2,
    );
    let painted = painted_text(&frame(&ctx, &m, Vec::new()).0);
    assert!(
        painted.iter().any(|t| t.contains("0 B read")),
        "{painted:?}"
    );
}

#[test]
fn a_clean_result_says_so_and_lists_what_was_read() {
    let ctx = crate::test_ui::ctx();
    let m = modal(report(vec![Identical, Identical, Identical], 300), 3);
    let painted = painted_text(&frame(&ctx, &m, Vec::new()).0);
    assert!(
        painted.contains(&"All 3 files are byte-for-byte identical.".to_string()),
        "{painted:?}"
    );
    assert!(painted.contains(&"/d/copy2.bin".to_string()), "{painted:?}");
    assert!(
        painted.contains(&"compared against".to_string()),
        "{painted:?}"
    );
    assert!(painted.contains(&"Close".to_string()), "{painted:?}");
}

/// The case the feature exists for: same size, same head, different bytes.
#[test]
fn a_mismatch_names_the_file_and_the_offset() {
    let ctx = crate::test_ui::ctx();
    let m = modal(report(vec![Identical, DiffersAt(1_234_567)], 2), 2);
    let painted = painted_text(&frame(&ctx, &m, Vec::new()).0);
    assert!(
        painted.contains(&"1 of 2 files is not identical.".to_string()),
        "{painted:?}"
    );
    assert!(
        painted.contains(&"differs at byte 1,234,567 of 4.0 MB".to_string()),
        "{painted:?}"
    );
    assert!(painted.contains(&"/d/copy1.bin".to_string()), "{painted:?}");
}

/// The report someone reads before deleting something has to answer the
/// question it provokes: the files open identically, so how do they differ?
#[test]
fn a_mismatch_explains_a_difference_nobody_can_see() {
    let ctx = crate::test_ui::ctx();
    let m = modal(report(vec![Identical, DiffersAt(91)], 2), 2);
    let painted = painted_text(&frame(&ctx, &m, Vec::new()).0).join(" ");
    assert!(
        painted.contains("this read every byte"),
        "the report does not say what it did: {painted:?}"
    );
    assert!(
        painted.contains("metadata") && painted.contains("revision"),
        "nothing explains an invisible difference: {painted:?}"
    );
}

/// …and does not raise the question when there is nothing to explain.
#[test]
fn a_clean_result_does_not_explain_a_difference_it_did_not_find() {
    let ctx = crate::test_ui::ctx();
    let m = modal(report(vec![Identical, Identical], 2), 2);
    let painted = painted_text(&frame(&ctx, &m, Vec::new()).0).join(" ");
    assert!(
        !painted.contains("metadata"),
        "an identical group was told about differences: {painted:?}"
    );
}

#[test]
fn a_cancelled_run_says_so_rather_than_showing_a_verdict() {
    let ctx = crate::test_ui::ctx();
    let m = modal(VerifyState::Cancelled, 2);
    let painted = painted_text(&frame(&ctx, &m, Vec::new()).0);
    assert!(
        painted.contains(&"Verification cancelled.".to_string()),
        "{painted:?}"
    );
    assert!(
        !painted.iter().any(|t| t.contains("identical")),
        "a cancelled run claimed a verdict: {painted:?}"
    );
}

/// Every state's dismiss button reports the dismissal, whatever it is called.
#[test]
fn both_dismiss_buttons_report_the_dismissal() {
    for (label, state) in [
        (
            "Cancel",
            VerifyState::Running {
                bytes_read: 1,
                bytes_total: 2,
            },
        ),
        ("Close", VerifyState::Cancelled),
        ("Close", report(vec![Identical, Identical], 8)),
    ] {
        let ctx = crate::test_ui::ctx();
        let m = modal(state, 2);
        let (out, _) = frame(&ctx, &m, Vec::new());
        let pos =
            painted_text_center(&out, label).unwrap_or_else(|| panic!("no {label} button painted"));
        let (_, closed) = frame(&ctx, &m, click_at(pos));
        assert!(closed, "clicking {label} did not dismiss the modal");
    }
}

#[test]
fn every_verdict_reads_as_a_sentence_about_the_file() {
    let line = |v: &MemberVerdict, reference| verdict_line(v, reference, 2_000_000);
    assert_eq!(line(&Identical, false), "identical");
    assert_eq!(line(&Identical, true), "compared against");
    // Where in the file, not just how far in: byte 0 of 2 MB is the format's
    // own header, which is what makes an invisible difference make sense.
    assert_eq!(line(&DiffersAt(0), false), "differs at byte 0 of 2.0 MB");
    assert_eq!(
        line(&DiffersAt(1_048_576), false),
        "differs at byte 1,048,576 of 2.0 MB"
    );
    assert_eq!(
        line(
            &LengthDiffers {
                len: 2048,
                reference_len: 1024
            },
            false
        ),
        "size differs: 2.0 KB against 1.0 KB"
    );
    assert!(line(&CannotRead("/d/x: denied".into()), false)
        .contains("could not be read — /d/x: denied"));
}

#[test]
fn the_summary_counts_what_it_found() {
    let of = |verdicts: Vec<MemberVerdict>, reference| {
        summary_line(&VerifyReport {
            reference,
            reference_len: REFERENCE_LEN,
            verdicts,
            bytes_read: 0,
        })
    };
    assert_eq!(
        of(vec![Identical, Identical], Some(0)),
        "All 2 files are byte-for-byte identical."
    );
    assert_eq!(
        of(vec![Identical, DiffersAt(4)], Some(0)),
        "1 of 2 files is not identical."
    );
    assert_eq!(
        of(vec![Identical, DiffersAt(4), DiffersAt(9)], Some(0)),
        "2 of 3 files are not identical."
    );
    // A group of one cannot disagree with itself, and saying "all 1 files are
    // identical" would read as an answer to a question nobody asked.
    assert_eq!(
        of(vec![Identical], Some(0)),
        "Nothing to compare: the group holds one file."
    );
    assert_eq!(
        of(
            vec![CannotRead("gone".into()), CannotRead("gone".into())],
            None
        ),
        "None of these files could be read."
    );
}
