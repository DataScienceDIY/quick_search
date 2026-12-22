//! The cascade's six scan passes: a prelude and a per-row classifier
//! each, all driven through [`Cx::scan_pass`]'s shared skeleton.

use super::*;
use crate::snippet::{whole_field, Snippet};

/// What a row matched on, for its snippet.
enum Matched {
    /// This range of the name, or of the path for a path tier.
    Field((usize, usize)),
    /// The body, around this window.
    Body(Snippet),
}

/// The row's decompressed document body (column 5), or `None` where no text
/// is stored or the blob will not decode.
fn stored_text<'d>(
    row: &rusqlite::Row<'_>,
    doc: &'d mut crate::db::repo::DocDecoder,
) -> Result<Option<&'d str>, String> {
    let blob: Option<&[u8]> = row
        .get_ref(5)
        .map_err(|e| e.to_string())?
        .as_blob_or_null()
        .map_err(|e| e.to_string())?;
    Ok(blob.and_then(|b| doc.decode(b)))
}

/// Scan of `files` narrowed by `predicate`, for the passes over names and
/// paths.
fn files_scan_sql(predicate: &str, filter_sql: &str) -> String {
    format!(
        "SELECT {} FROM files f WHERE {}{}",
        HIT_COLUMNS, predicate, filter_sql
    )
}

/// Scan of every stored document body, for a pass with no usable FTS narrowing.
fn doc_scan_sql(filter_sql: &str) -> String {
    format!(
        "SELECT {}, dt.text_zstd \
         FROM documents_text dt JOIN files f ON f.id = dt.file_id WHERE 1=1{}",
        HIT_COLUMNS, filter_sql
    )
}

/// The scan behind a `searchabletext MATCH` prefilter. Every candidate is
/// verified against its stored text, and a row with a posting always has
/// some: text is stored whenever there is any.
fn fts_match_sql(filter_sql: &str) -> String {
    format!(
        "SELECT {}, dt.text_zstd \
         FROM searchabletext \
         JOIN files f ON f.id = searchabletext.rowid \
         JOIN documents_text dt ON dt.file_id = f.id \
         WHERE searchabletext MATCH ?{}",
        HIT_COLUMNS, filter_sql
    )
}

impl<'a> Cx<'a> {
    /// The SQL and parameters for a scan over document bodies: an FTS MATCH on
    /// `expr` when there is one, else every stored document.
    fn body_scan(&self, expr: Option<String>) -> (String, Vec<Value>) {
        match expr {
            Some(expr) => (
                fts_match_sql(&self.query.filter_sql),
                self.params_with_filters(vec![Value::Text(expr)]),
            ),
            None => (
                doc_scan_sql(&self.query.filter_sql),
                self.params_with_filters(Vec::new()),
            ),
        }
    }

    /// The fuzzy passes' matcher when fuzzy search is on; see [`matcher_for`].
    fn fuzzy_matcher(&self) -> Option<(usize, Bitap)> {
        if !self.options.fuzzy {
            return None;
        }
        matcher_for(self.query, self.options.fuzzy_max_edits)
    }

    /// One scan pass: prepare `sql`, stream rows, and emit each one `classify`
    /// matches, or defer it when the match is in the path; only the prelude
    /// and `classify` differ per pass. Returns Ok(false) on cancellation.
    /// `classify` receives the reassembled path and the name as a borrowed
    /// slice of it, and returns the rank, whose integer part is the stage,
    /// and what matched.
    fn scan_pass(
        &mut self,
        sql: &str,
        params: Vec<Value>,
        mut classify: impl FnMut(
            &mut Self,
            &rusqlite::Row<'_>,
            i64,
            &str,
            &str,
        ) -> Result<Option<(f64, Matched)>, String>,
    ) -> Result<bool, String> {
        let conn = self.conn;
        // Cached: the same statements re-run on every keystroke.
        let mut stmt = conn.prepare_cached(sql).map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(rusqlite::params_from_iter(params))
            .map_err(|e| e.to_string())?;

        let mut buf: Vec<SearchHit> = Vec::new();
        let mut clock = FlushClock::new();
        // One path buffer per scan; a local because classifiers take `&mut Self`.
        let mut path = String::new();
        // The worst path hit still held once the buffer has been cut.
        let mut cutoff: Option<usize> = None;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            if self.cancelled() {
                return Ok(false);
            }
            let file_id: i64 = col(row, 0)?;
            let borrowed = |idx| -> Result<&str, String> {
                row.get_ref(idx)
                    .map_err(|e| e.to_string())?
                    .as_str()
                    .map_err(|e| e.to_string())
            };
            path.clear();
            // Every stored parent already ends in a separator (`dir_to_db_parent`).
            path.push_str(borrowed(2)?);
            // The parent is written whole, so this offset stays a char boundary.
            let name_at = path.len();
            path.push_str(borrowed(1)?);
            if self.skip(file_id, &path) {
                continue;
            }
            let name = &path[name_at..];
            let Some((rank, matched)) = classify(self, row, file_id, &path, name)? else {
                continue;
            };
            let stage = rank as u8;
            // The path tiers rank below stages that have not run yet.
            let held_back = stage >= 9;
            if let Some(worst) = cutoff.filter(|_| held_back) {
                if key_order((rank, name, &path), &self.held(stage)[worst]).is_gt() {
                    continue;
                }
            }
            let hit = SearchHit {
                file_id,
                name: name.to_string(),
                path: path.clone(),
                // Signed in SQLite; without the clamp a corrupt `-1` would
                // become 18 exabytes on the way to `u64`.
                size: col::<i64>(row, 3)?.max(0) as u64,
                mtime: col(row, 4)?,
                rank,
                stage,
                snippet: Some(match matched {
                    Matched::Field(range) => {
                        whole_field(if held_back { &path } else { name }, range)
                    }
                    Matched::Body(window) => window,
                }),
            };
            if held_back {
                cutoff = self.defer(hit).or(cutoff);
                continue;
            }
            // No cap here: `flush_if_due` hands the buffer over at every
            // `batch` rows, so only deferred hits accumulate.
            buf.push(hit);
            self.flush_if_due(&mut buf, &mut clock);
            // Stop once the display limit is full, with rows left unexamined,
            // so the set may be cut. What it keeps is the first `limit` found,
            // not the best: the known exception on [`Cx::flush_pass`].
            if self.remaining() == 0 {
                self.limited = true;
                break;
            }
        }
        drop(rows);
        if self.cancelled() {
            return Ok(false);
        }
        self.flush_pass(buf);
        Ok(true)
    }

    /// Pass A: ranks 1–4 now, ranks 9–10 deferred, from one `files` scan.
    /// Returns Ok(false) on cancellation.
    pub(super) fn pass_filename(&mut self) -> Result<bool, String> {
        let query = self.query;
        let pattern = &query.pattern;
        let with_paths = path_tiers_enabled(pattern);
        // The prefilter must stay a superset of what the classifier accepts
        // (see `search/prefilter.rs`): the pattern with each star an unescaped
        // `%`, on the path when it may match there. A wildcard's classifier
        // folds Unicode case, so its text gets [`prefilter::like_text`]'s
        // `_`s; a literal's folds ASCII only, as `LIKE` does.
        let like = pattern
            .segments()
            .iter()
            .map(|s| prefilter::like_text(s, pattern.is_wildcard()))
            .collect::<Vec<_>>()
            .join("%");
        let predicate = if with_paths {
            prefilter::PATH_LIKE
        } else {
            "f.name LIKE ? ESCAPE '\\'"
        };
        let sql = files_scan_sql(predicate, &query.filter_sql);
        let params = self.params_with_filters(vec![prefilter::like_containing(&like)]);
        self.scan_pass(&sql, params, |cx, _, file_id, path, name| {
            // None is a near-miss the superset prefilter let through: a `_`
            // that stood for another character, a star across a line break.
            let path_tiers = with_paths.then_some(path);
            let Some((rank, r)) = pattern.file_rank(name, path_tiers) else {
                return Ok(None);
            };
            if !cx.regex_accepts(file_id, path, None)? {
                return Ok(None);
            }
            Ok(Some((rank.into(), Matched::Field((r.start, r.end)))))
        })
    }

    /// Pass B: ranks 5–6 from one FTS MATCH, verified and counted in the
    /// decompressed text, and ranked within each by BM25 on that count and
    /// the text's length ([`crate::search::rank`]).
    pub(super) fn pass_fulltext(&mut self) -> Result<bool, String> {
        let query = self.query;
        let pattern = &query.pattern;
        if pattern.literal_char_count() < prefilter::TRIGRAM_FLOOR {
            // Below the trigram floor the MATCH can't return anything.
            return Ok(true);
        }
        // A literal term is one segment; a wildcard narrows with an AND of
        // its segments of 3+ characters, each asked for as the index allows
        // ([`prefilter::fts_literal`]); with none (`ab*cd`) the pass scans
        // every stored document. Every row is pattern-verified either way,
        // which is what makes an index without positions exact.
        let match_expr = Some(
            pattern
                .segments()
                .iter()
                .filter_map(|s| prefilter::fts_literal(s, self.positions))
                .collect::<Vec<_>>()
                .join(" AND "),
        )
        .filter(|expr| !expr.is_empty());
        let (sql, params) = self.body_scan(match_expr);
        let mut doc = crate::db::repo::DocDecoder::new()?;
        let mut lower = String::new();
        self.scan_pass(&sql, params, |cx, row, file_id, path, _| {
            // A body that will not decode cannot be verified.
            let Some(text) = stored_text(row, &mut doc)? else {
                return Ok(None);
            };
            let Some(m) = super::body_match(pattern, text, &mut lower) else {
                return Ok(None);
            };
            if !cx.regex_accepts(file_id, path, Some(text))? {
                return Ok(None);
            }
            let rank = cx.full_text_rank(m.stage, m.count, text.len())?;
            Ok(Some((rank, Matched::Body(m.snippet))))
        })
    }

    /// Pass C: rank 7 now, rank 11 deferred. One bitap sweep over names,
    /// falling back to the full path when the name misses.
    ///
    /// Prefiltered with pass D's pigeonhole split: one of the `k+1` chunks
    /// survives `≤k` edits verbatim ([`pigeonhole_chunks`]), so "the path
    /// holds one of them" is a superset of both tiers
    /// ([`prefilter::Required::like_predicate`]); `LIKE` folds ASCII case,
    /// as the matcher does. Terms too short to split (under 9 characters at
    /// the default `k = 2`) scan the whole table.
    ///
    /// Measured (`benches/search_perf.rs`, fuzzy pairing, 200k rows, warm):
    /// `quartzite` 113 → 62 ms plain and 113 → 59 keyed; `quartzites`
    /// 112 → 97 and 110 → 97 (its split ends in a weak 3-char chunk); the
    /// short-term fallback rows did not move.
    pub(super) fn pass_fuzzy_filename(&mut self) -> Result<bool, String> {
        let Some((k, bitap)) = self.fuzzy_matcher() else {
            return Ok(true);
        };
        let query = self.query;
        let with_paths = path_tiers_enabled(&query.pattern);

        let (predicate, terms) = pigeonhole_chunks(&query.term, k)
            .and_then(|chunks| {
                prefilter::Required::new(chunks.iter().map(|c| c.to_string()).collect())
            })
            .map(|req| req.like_predicate(false))
            .unwrap_or_else(|| ("1=1".to_string(), Vec::new()));

        let sql = files_scan_sql(&predicate, &query.filter_sql);
        let params = self.params_with_filters(terms);
        self.scan_pass(&sql, params, |cx, _, file_id, path, name| {
            // The name wins when both fire. Fields are read as stored: the
            // matcher folds in its mask table.
            let (rank, range) = match bitap.best_distance_and_first(name.as_bytes()) {
                Some((distance, range)) => (7.0 + 0.1 * distance as f64, range),
                None if with_paths => match bitap.best_distance_and_first(path.as_bytes()) {
                    Some((distance, range)) => (11.0 + 0.1 * distance as f64, range),
                    None => return Ok(None),
                },
                None => return Ok(None),
            };
            if !cx.regex_accepts(file_id, path, None)? {
                return Ok(None);
            }
            Ok(Some((rank, Matched::Field(range))))
        })
    }

    /// Pass D: rank 8, bitap over the stored document texts.
    pub(super) fn pass_fuzzy_fulltext(&mut self) -> Result<bool, String> {
        let Some((k, bitap)) = self.fuzzy_matcher() else {
            return Ok(true);
        };

        // Candidate prefilter: the pigeonhole split is a sound superset (see
        // [`pigeonhole_chunks`] and `search/prefilter.rs`); a term too short
        // to split scans every document.
        let expr = pigeonhole_chunks(&self.query.term, k)
            .and_then(|chunks| {
                prefilter::Required::new(chunks.iter().map(|c| c.to_string()).collect())
            })
            .and_then(|required| required.fts_expr(self.positions));
        let (sql, params) = self.body_scan(expr);
        // No fold buffer: the matcher folds in its mask table.
        let mut doc = crate::db::repo::DocDecoder::new()?;
        self.scan_pass(&sql, params, |cx, row, file_id, path, _| {
            let Some(text) = stored_text(row, &mut doc)? else {
                return Ok(None);
            };
            let Some((count, snippet)) = super::fuzzy_snippet(&bitap, text) else {
                return Ok(None);
            };
            if !cx.regex_accepts(file_id, path, Some(text))? {
                return Ok(None);
            }
            let rank = cx.full_text_rank(8, count, text.len())?;
            Ok(Some((rank, Matched::Body(snippet))))
        })
    }

    /// Regex-only pass over `files`: name hits reuse rank 4, path hits defer
    /// to rank 10, so stage-based rendering needs no new cases. Narrowed by
    /// the pattern's required literals
    /// ([`crate::search::prefilter::Required::like_predicate`]), with every
    /// character the regex's Unicode folding could match beyond ASCII case
    /// left as `_`. A pattern with no literal (`\d+`) still scans every name
    /// and path per keystroke, and so, nearly, does a Cyrillic or Greek
    /// literal, which keeps no character.
    pub(super) fn pass_regex_name(&mut self) -> Result<bool, String> {
        let query = self.query;
        let re = query.regex.as_ref().expect("regex-only pass list");
        let (predicate, terms) = re
            .required()
            .map(|r| r.like_predicate(true))
            .unwrap_or_else(|| ("1=1".to_string(), Vec::new()));
        let sql = files_scan_sql(&predicate, &query.filter_sql);
        let params = self.params_with_filters(terms);
        self.scan_pass(&sql, params, |_, _, _, path, name| {
            let (rank, r) = if let Some(r) = re.find_first(name) {
                (4.0, r)
            } else if let Some(r) = re.find_first(path) {
                (10.0, r)
            } else {
                return Ok(None);
            };
            Ok(Some((rank, Matched::Field((r.start, r.end)))))
        })
    }

    /// Regex-only pass over every stored document text, reusing rank 6.
    /// Narrowed by required literals through
    /// [`crate::search::prefilter::Required::fts_expr`]; without a usable set
    /// this decompresses and regex-scans every document per keystroke.
    pub(super) fn pass_regex_content(&mut self) -> Result<bool, String> {
        let query = self.query;
        let re = query.regex.as_ref().expect("regex-only pass list");
        let expr = re.required().and_then(|r| r.fts_expr(self.positions));
        let (sql, params) = self.body_scan(expr);
        let mut doc = crate::db::repo::DocDecoder::new()?;
        self.scan_pass(&sql, params, |cx, row, _, _, _| {
            let Some(text) = stored_text(row, &mut doc)? else {
                return Ok(None);
            };
            let (count, Some(first)) = re.count_and_first(text) else {
                return Ok(None);
            };
            // A greedy user regex can match megabytes; clamp before the window.
            let r = clamp_match_range(text, first, SNIPPET_WINDOW_BYTES);
            let snippet = snippet::window_around(text, (r.start, r.end), SNIPPET_WINDOW_BYTES);
            let rank = cx.full_text_rank(6, count, text.len())?;
            Ok(Some((rank, Matched::Body(snippet))))
        })
    }
}
