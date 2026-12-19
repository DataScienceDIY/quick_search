//! Full-text ranking: BM25's term weight, without idf.
//!
//! A match count says less in a long text than in a short one, and each
//! further occurrence says less than the one before it. BM25 weighs both,
//! with its standard constants (k1 = 1.2, b = 0.75, untuned). The idf part
//! is left out: the cascade ranks one term, where idf is the same for every
//! hit, and in quicksearch-mcp's multi-term `find` it moved known-item
//! NDCG@10 by 0.000–0.009 for one extra FTS count per term per query.
//! Without idf, BM25 raised NDCG@10 over the count alone by 0.009–0.074
//! on labeled known-item queries over memories, code and documents
//! (2026-12-18); length normalization gave almost all of that.
//!
//! Every caller already holds a hit's decoded text, so the per-hit inputs
//! (count, length) are free. The one index-wide input, the mean text length,
//! is one row the index keeps as texts come and go
//! ([`crate::db::repo::mean_text_len`]).

const K1: f64 = 1.2;
const B: f64 = 0.75;

/// The weight of `tf` occurrences in a text of `len` bytes, where the
/// index's texts average `avg_len` bytes: 0 for none, rising toward
/// `K1 + 1` as `tf` grows, and lower for the same count in a longer text.
/// An `avg_len` under 1 (an index with no stored text) is read as 1.
pub fn bm25(tf: usize, len: usize, avg_len: f64) -> f64 {
    if tf == 0 {
        return 0.0;
    }
    let tf = tf as f64;
    let norm = K1 * (1.0 - B + B * len as f64 / avg_len.max(1.0));
    tf * (K1 + 1.0) / (tf + norm)
}

/// [`bm25`] as the fraction of a cascade rank, lower for a stronger match:
/// strictly between 0 and 1 for any hit (`tf` 1 or more, a stored text of
/// at most 64 MiB), so a hit stays inside its stage. `tf` 0 would give 1,
/// the next stage's base; no hit has it.
pub fn rank_frac(tf: usize, len: usize, avg_len: f64) -> f64 {
    1.0 - bm25(tf, len, avg_len) / (K1 + 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    /// Worked by hand: norm = 1.2 * (0.25 + 0.75 * len / avg).
    #[test]
    fn bm25_matches_hand_values() {
        // len = avg: norm = 1.2, so 2 * 2.2 / 3.2.
        assert!(close(bm25(2, 100, 100.0), 1.375));
        // len = 2 * avg: norm = 1.2 * 1.75 = 2.1, so 2.2 / 3.1.
        assert!(close(bm25(1, 200, 100.0), 2.2 / 3.1));
        // len = 0: norm = 0.3, so 3 * 2.2 / 3.3.
        assert!(close(bm25(3, 0, 100.0), 2.0));
    }

    #[test]
    fn no_occurrence_weighs_nothing() {
        assert_eq!(bm25(0, 10, 100.0), 0.0);
        assert_eq!(rank_frac(0, 10, 100.0), 1.0);
    }

    #[test]
    fn the_same_count_weighs_more_in_a_shorter_text() {
        assert!(bm25(3, 50, 100.0) > bm25(3, 500, 100.0));
    }

    /// Each occurrence adds, less than the one before, never past k1 + 1.
    #[test]
    fn counts_saturate_below_k1_plus_one() {
        let w: Vec<f64> = [1, 2, 3, 10, 1000, 1 << 26]
            .iter()
            .map(|&tf| bm25(tf, 100, 100.0))
            .collect();
        assert!(w.windows(2).all(|p| p[0] < p[1]), "{:?}", w);
        // The second occurrence adds more than the third.
        assert!(w[1] - w[0] > w[2] - w[1], "{:?}", w);
        assert!(w.iter().all(|&x| x < K1 + 1.0), "{:?}", w);
    }

    /// Length can outweigh count: one mention in a short note beats two in
    /// a text twenty times the mean.
    #[test]
    fn length_can_outweigh_count() {
        assert!(bm25(1, 50, 100.0) > bm25(2, 2000, 100.0));
    }

    /// An index with no text (mean 0), a mean under 1 or a NaN reads as 1:
    /// finite weights, never a division by zero.
    #[test]
    fn a_degenerate_mean_still_gives_a_finite_weight() {
        for avg in [0.0, 0.5, -3.0, f64::NAN] {
            let w = bm25(2, 40, avg);
            assert!(w.is_finite() && w > 0.0, "avg {} gave {}", avg, w);
            assert!(close(w, bm25(2, 40, 1.0)), "avg {}", avg);
        }
    }

    /// The fraction stays inside the stage for any real hit, at the extremes
    /// of count and length: a 64 MiB text (the decoder's ceiling) under the
    /// smallest mean, and a count as high as such a text allows.
    #[test]
    fn rank_frac_stays_strictly_inside_the_stage() {
        const MAX_TEXT: usize = 64 << 20;
        for (tf, len) in [(1, 0), (1, MAX_TEXT), (MAX_TEXT, MAX_TEXT), (MAX_TEXT, 0)] {
            let f = rank_frac(tf, len, 1.0);
            assert!(f > 0.0 && f < 1.0, "tf {} len {} gave {}", tf, len, f);
        }
    }

    /// A stronger match gets a lower (better) fraction.
    #[test]
    fn rank_frac_falls_as_the_match_strengthens() {
        assert!(rank_frac(5, 100, 100.0) < rank_frac(1, 100, 100.0));
        assert!(rank_frac(1, 50, 100.0) < rank_frac(1, 500, 100.0));
    }
}
