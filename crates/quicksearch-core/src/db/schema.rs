//! SQL strings for the current schema; there is no upgrade path.
//!
//! # Page caches
//!
//! Connections differ only in whether they write and in their page cache (see
//! [`pragmas`]). A filled cache is the system `malloc`'s heap, not mimalloc's;
//! see [`crate::platform::Allocator`].
//!
//! | Cache | Connection | Lifetime | Size |
//! |---|---|---|---|
//! | [`WRITER_CACHE_KIB`] | bulk indexer writer, then post-run maintenance | one run | 8 MiB |
//! | [`INCREMENTAL_CACHE_KIB`] | coordinator's writer | released when idle | 4 MiB |
//! | [`search_cache_kib`] | search worker | held across a typing session | [`recommended_search_cache_mib`] |
//! | [`READER_CACHE_KIB`] | one-shot readers | a single query | 4 MiB |
//! | [`WALK_READER_CACHE_KIB`] | per-root walk prefetch and content feeder | the run | 1 MiB |

/// The bulk indexer's write connection, one per run, and any other writer that
/// opens an existing index ([`crate::db::open_existing`]).
pub const WRITER_CACHE_KIB: i64 = 8192;

/// The coordinator's long-lived write connection. It holds whatever its cache
/// reaches until the coordinator settles, so this bounds it.
pub const INCREMENTAL_CACHE_KIB: i64 = 4096;

/// The one-shot readers.
pub const READER_CACHE_KIB: i64 = 4096;

/// A root's own reader: the walk's row prefetch, then the content pass's
/// feeder. Two can exist per root, so the cache multiplies by root count;
/// raise it if the prefetcher falls behind. The feeder's cold scan is paid
/// here rather than on the writer, which would stall every other root's walk
/// while it ran.
pub const WALK_READER_CACHE_KIB: i64 = 1024;

/// The pragmas of one connection, with a page cache of `cache_kib`.
///
/// `PRAGMA mmap_size` is absent: it would make memory behavior differ between
/// protected and unprotected installs.
///
/// The last three are for a writer; a reader never writes the log they govern.
/// `synchronous = NORMAL` under WAL risks only the last commit on power loss,
/// which an index re-derivable from disk can afford. Without
/// `journal_size_limit` the `-wal` keeps its high-water size after any
/// checkpoint that is not a successful TRUNCATE, and a TRUNCATE held back by a
/// reader or by the checkpoint lock fails with `busy = 1` and leaves the log at
/// its size ([`crate::db::repo::checkpoint_truncate`]). SQLite applies the
/// limit at the first commit after the log restarts, so the next writer
/// reclaims the space.
pub fn pragmas(write: bool, cache_kib: i64) -> String {
    // Negative `cache_size` is KiB; a positive one would be a page count.
    let mut sql = format!(
        "PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -{};
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = ON;",
        cache_kib
    );
    if write {
        sql.push_str(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = {};",
            crate::config::MINIMUM_WAL_SIZE
        ));
    }
    sql
}

/// Cache ceiling for an unencrypted index, whatever its size.
///
/// `benches/search_perf.rs` swept 1–256 MiB on 200k–1M files. A plain index,
/// where a page-cache miss is a `memcpy` from the OS cache, has no cliff, but
/// it runs 10–25% faster once the cache holds the `files` table (600k: 43.0 ms
/// per keystroke at 16 MiB, 34.4 ms at 1.2x the table). It is kept at a flat
/// 16 MiB by choice, for memory. Only SQLCipher makes a miss expensive: it
/// caches pages decrypted, so a miss pays the AES-CBC again.
pub const SEARCH_CACHE_PLAIN_MIB: i64 = 16;

/// Floor and ceiling for the derived value. The floor is the smallest the
/// sweep found sufficient.
///
/// The cap limits resident memory. It binds at about 1.5M files, and the knee
/// (1.05x the `files` table, about 127 B per file) passes it at about 1.6M,
/// beyond which an encrypted index sits under its knee and runs 1.5–1.7x
/// slower. Trading memory for that speed is the user's call, through
/// [`SEARCH_CACHE_OVERRIDE_MAX_MIB`].
pub const SEARCH_CACHE_MIN_MIB: i64 = 16;
pub const SEARCH_CACHE_MAX_MIB: i64 = 192;

/// Ceiling on an explicit `[search] cache_size_mib`, well above the automatic
/// cap: the override exists for a large encrypted index whose knee is past
/// [`SEARCH_CACHE_MAX_MIB`].
pub const SEARCH_CACHE_OVERRIDE_MAX_MIB: i64 = 1024;

/// Refuses to compile if the override ceiling drops to the automatic one,
/// which would re-cap the escape hatch.
const _: () = assert!(SEARCH_CACHE_OVERRIDE_MAX_MIB > SEARCH_CACHE_MAX_MIB);
const _: () = assert!(SEARCH_CACHE_MIN_MIB <= SEARCH_CACHE_MAX_MIB);

/// Cache bytes to allow per indexed file: 121 bytes per `files` row times
/// 1.05, where the knee sits, is 127 B; about 4% of margin makes 132.
///
/// Every keystroke rescans the `files` table (filename queries are a `LIKE`
/// scan with no FTS), so the working set is that table and the knee is the
/// first ceiling that holds it: `benches/search_perf.rs` counts a miss for
/// nearly every page of it at a ceiling of its own size, and none at 1.05x,
/// from 200k to 1M files. 121 B/row assumes ordinary path lengths; rows over
/// ~4% wider, as in a much deeper tree, sit under the knee, which
/// `[search] cache_size_mib` covers.
pub const SEARCH_CACHE_BYTES_PER_FILE: i64 = 132;

/// The cache ceiling this index wants, in MiB.
pub fn recommended_search_cache_mib(files: i64, keyed: bool) -> i64 {
    if !keyed {
        return SEARCH_CACHE_PLAIN_MIB;
    }
    let want = files.max(0).saturating_mul(SEARCH_CACHE_BYTES_PER_FILE) / (1024 * 1024);
    want.clamp(SEARCH_CACHE_MIN_MIB, SEARCH_CACHE_MAX_MIB)
}

/// The search worker's page cache for a ceiling of `cache_mib`:
/// [`recommended_search_cache_mib`], or the user's override. Clamped to the
/// override's ceiling: a caller may ask for more than the automatic cap, and
/// only nonsense is refused here.
pub fn search_cache_kib(cache_mib: i64) -> i64 {
    cache_mib.clamp(SEARCH_CACHE_MIN_MIB, SEARCH_CACHE_OVERRIDE_MAX_MIB) * 1024
}

/// The full current schema, applied to a fresh or just-wiped DB. FTS5 is
/// contentless (see [`fts_create_sql`]); canonical extracted text lives in
/// `documents_text`, zstd-compressed.
///
/// `idx_files_parent` is row identity and the only index `parent` needs. It
/// does not cover the change-detection stamp: the walk prefetcher fetches each
/// row, which it can afford because it runs ahead of the walk workers and a
/// directory's rows are rowid-adjacent. `mtime` cannot join the key, because
/// `UNIQUE(parent, name, mtime)` would admit the same file twice. If the
/// prefetcher falls behind, raise [`WALK_READER_CACHE_KIB`] rather than adding
/// a covering index.
///
/// `type` has no index: the kind filter's `(f.type & ?) != 0` is not sargable.
/// Nor do `mtime` and `mime`, which only the `modified:` and `mime:` filters
/// could seek, while every write paid for both: without them 100k tiny files
/// indexed in 0.41 s instead of 0.47, and the filters cost what the `files`
/// scan behind every filename query already does.
///
/// `idx_files_hash` is left out on purpose and built after the first run; see
/// [`crate::db::repo::build_hash_index`].
///
/// `documents_text` holds a row only when the extractor produced text (an
/// audio file with empty tags is done but has none), so `files.content_state`
/// is the authority on "content indexed". `text_len` is the decoded length
/// in bytes, ahead of the blob so that reading it never walks the blob's
/// overflow pages.
///
/// `text_stats` is one row: how many `documents_text` rows there are and
/// their total `text_len`, for the mean text length full-text ranking reads
/// ([`crate::db::repo::mean_text_len`]). Every write to `documents_text` goes
/// through `db::repo`, which keeps the row in the same transaction, and
/// removes texts before any `files` row whose `ON DELETE CASCADE` would take
/// them unseen. Not by triggers: a trigger makes each write a multi-row one,
/// which SQLite wraps in a statement savepoint, and FTS5 flushes its pending
/// index at every savepoint. Storing one text took 19–24 µs with them, 5
/// without.
pub const SCHEMA_CURRENT: &str = r#"
CREATE TABLE schema_info (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- `parent` always ends in the platform separator; see `dir_to_db_parent` for
-- why the design requires that.
CREATE TABLE files (
    id            INTEGER PRIMARY KEY,
    name          TEXT    NOT NULL,
    parent        TEXT    NOT NULL,
    size          INTEGER NOT NULL,
    mtime         INTEGER NOT NULL,
    mime          TEXT,
    type          INTEGER NOT NULL DEFAULT 0,
    content_state INTEGER NOT NULL DEFAULT 0,   -- 0=pending 1=done 2=failed 3=n/a
    hash          BLOB
);

CREATE UNIQUE INDEX idx_files_parent ON files(parent, name);
CREATE INDEX idx_files_content_pending ON files(id) WHERE content_state = 0;

CREATE TABLE failed_files (
    file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    reason  TEXT,
    ts      INTEGER NOT NULL
);

CREATE TABLE documents_text (
    file_id    INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    text_len   INTEGER NOT NULL,
    text_zstd  BLOB    NOT NULL
);

CREATE TABLE text_stats (
    id    INTEGER PRIMARY KEY CHECK (id = 0),
    texts INTEGER NOT NULL,
    bytes INTEGER NOT NULL
);
INSERT INTO text_stats(id, texts, bytes) VALUES (0, 0, 0);
"#;

/// The database page size, applied at creation and fixed for the file's life.
///
/// 8192 rather than the SQLite and SQLCipher default of 4096. From
/// `benches/page_geometry.rs`, which swept 1024→65536 on a keyed 200k-file
/// index:
///
/// | page | size | seed rows/s | scattered rows | cold name |
/// |---|---|---|---|---|
/// | 4096 | 60.9 MiB | 62,500 | 1.08 ms | 20.6 ms |
/// | **8192** | **59.2 MiB** | **66,667** | **1.44 ms** | **18.5 ms** |
/// | 16384 | 58.6 MiB | 66,667 | 2.22 ms | 19.8 ms |
///
/// A scattered row fetch decrypts a whole page to read one row, so it wants a
/// small page; the `files` scan behind every filename query wants a large one.
///
/// **Changing this is not a free edit**; see [`PROFILES_PREVIOUS`].
pub const PAGE_SIZE: i64 = 8192;

/// Which authenticator SQLCipher applies to every page, and so how much of
/// each page it spends on one.
///
/// **The shipped mode is a weakened setting; see [`HMAC_MODE`].** The cipher
/// is fixed (SQLCipher 4 dropped `PRAGMA cipher` and the provider hard-codes
/// AES-256-CBC), so this is the only lever the build has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HmacMode {
    /// No per-page authenticator. The reserve is the IV alone.
    Off,
    Sha256,
    /// SQLCipher's own default.
    Sha512,
}

impl HmacMode {
    /// Bytes taken off the end of every page: a 16-byte IV plus the digest,
    /// rounded up to the 16-byte AES block. Both digests here are already a
    /// multiple of it, so nothing rounds.
    pub const fn reserve(self) -> i64 {
        match self {
            HmacMode::Off => 16,
            HmacMode::Sha256 => 16 + 32,
            HmacMode::Sha512 => 16 + 64,
        }
    }

    /// The pragmas selecting it, to run before `PRAGMA key`.
    ///
    /// They set SQLCipher's process defaults rather than the per-connection
    /// `cipher_use_hmac`/`cipher_hmac_algorithm`, which cannot lower a reserve
    /// `PRAGMA key` has already installed; see `db::open::key_and_probe`, which
    /// holds the lock they need. Both statements are emitted for every mode,
    /// so the globals never keep what a previous open left.
    pub const fn default_pragmas(self) -> &'static str {
        match self {
            HmacMode::Off => {
                "PRAGMA cipher_default_use_hmac = OFF; \
                 PRAGMA cipher_default_hmac_algorithm = HMAC_SHA512;"
            }
            HmacMode::Sha256 => {
                "PRAGMA cipher_default_use_hmac = ON; \
                 PRAGMA cipher_default_hmac_algorithm = HMAC_SHA256;"
            }
            HmacMode::Sha512 => {
                "PRAGMA cipher_default_use_hmac = ON; \
                 PRAGMA cipher_default_hmac_algorithm = HMAC_SHA512;"
            }
        }
    }

    /// For logs, and for the "Show database key" dialog, which tells another
    /// SQLCipher tool what to expect.
    pub const fn label(self) -> &'static str {
        match self {
            HmacMode::Off => "off",
            HmacMode::Sha256 => "HMAC_SHA256",
            HmacMode::Sha512 => "HMAC_SHA512",
        }
    }
}

/// The per-page authenticator this build writes: none.
///
/// # Why it is off
///
/// Encryption here is for confidentiality at rest and to prevent a faster way for
/// non-authorized users or apps from scanning for sensitive files. The HMAC adds
/// integrity, not secrecy, and tampering is out of scope since whoever can write
/// the index can disrupt far more than a search tool. Since HMAC costs significant
/// performance it is left disabled.
///
/// # What it buys
///
/// The first search on a fresh connection, which is most of them: QuickSearch
/// is usually opened from its shortcut, searched and closed. On 200k files a
/// password makes that search 1.16x as slow with the HMAC off and 2.05x under
/// SHA-512, since every page decrypted is authenticated too; the duplicates
/// scan and indexing gain as well. Once the cache holds what a keystroke
/// reads, the modes measure alike.
///
/// SHA-256 is no middle way: it recovers 1.23x of the 2.05x, because the cost
/// is not the digest but the two OpenSSL provider lookups SQLCipher makes per
/// page whichever digest is chosen. Only `Off` removes them.
///
/// # Changing it is not a free edit
///
/// The reserve is part of the on-disk format, so a file written under another
/// mode does not decrypt at all. See [`PROFILES_PREVIOUS`].
pub const HMAC_MODE: HmacMode = HmacMode::Off;

/// A page size and an HMAC mode: everything about a keyed file's layout that
/// must be known before it can be read, because its header is ciphertext
/// until SQLCipher has been told both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub page_size: i64,
    pub hmac: HmacMode,
}

impl Profile {
    /// Bytes reserved on every page. Zero unencrypted: a plain file has
    /// neither an IV nor an authenticator.
    pub const fn reserve(self, keyed: bool) -> i64 {
        if keyed {
            self.hmac.reserve()
        } else {
            0
        }
    }
}

impl std::fmt::Display for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}-byte pages, HMAC {}",
            self.page_size,
            self.hmac.label()
        )
    }
}

/// The layout this build creates files at.
pub const PROFILE: Profile = Profile {
    page_size: PAGE_SIZE,
    hmac: HMAC_MODE,
};

/// Layouts earlier versions created files at, newest first.
///
/// A keyed file under another profile does not decrypt at all, so its version
/// cannot be read and `open::key_and_probe` would report
/// `KEY_MISMATCH: wrong-password`. `db::open` retries each entry first; a file
/// that opens under one is wiped and rebuilt at [`PROFILE`]. Unencrypted
/// files open under any profile and take the same path. Drop an entry only
/// when indexes still at that layout may be reported as a wrong password.
pub const PROFILES_PREVIOUS: &[Profile] = &[
    // Every protected index built before [`HMAC_MODE`] became `Off`: the
    // shipped page size under SQLCipher's own authenticator. First because it
    // is by far the common case, and the probe stops at the first profile that
    // answers.
    Profile {
        page_size: PAGE_SIZE,
        hmac: HmacMode::Sha512,
    },
    Profile {
        page_size: 4096,
        hmac: HmacMode::Sha512,
    },
];

/// FTS5's `pgsz` for `profile`, set once at creation and persisted in
/// `searchabletext_config`.
///
/// A table leaf holds `page − reserve − 35` bytes inline and an FTS5 record
/// takes `pgsz + 2`, so `pgsz ≤ page − reserve − 37`; `MARGIN` adds slack.
/// Missing the limit is silent and expensive: every full leaf spills to an
/// overflow page, a second fetch and decrypt per read. FTS5's default of 4050
/// fits only a plain 4096-byte page (keyed under HMAC-SHA512 it overflowed
/// 10954 of 12354 leaves) and wastes half of an 8192-byte page, so the value
/// follows both page size and [`HmacMode`].
pub fn fts_pgsz_for(profile: Profile, keyed: bool) -> i64 {
    /// Slack under the inline limit, in bytes.
    const MARGIN: i64 = 9;
    profile.page_size - profile.reserve(keyed) - 37 - MARGIN
}

/// Set [`fts_pgsz_for`] on a freshly created `searchabletext`, even when it
/// equals FTS5's default: the row is then redundant but harmless, and one
/// code path is simpler.
pub fn fts_set_pgsz(
    conn: &rusqlite::Connection,
    profile: Profile,
    keyed: bool,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO searchabletext(searchabletext, rank) VALUES('pgsz', ?1)",
        [fts_pgsz_for(profile, keyed)],
    )
    .map(|_| ())
}

/// FTS5's own default `pgsz`, from `FTS5_DEFAULT_PAGE_SIZE` in the amalgamation.
pub const FTS5_DEFAULT_PGSZ: i64 = 4050;

/// FTS5 virtual table DDL. Separate because the position setting is
/// config-driven.
///
/// Contentless FTS5 (`content=''`): column values are not stored.
/// `contentless_delete=1` (SQLite 3.43+) allows `DELETE FROM … WHERE rowid=?`
/// without replaying the original row text, at the cost of a modest tombstone
/// bitmap. Built-in `snippet()` is unavailable in contentless mode, so
/// snippets are cut in Rust from `documents_text`.
///
/// One column: only document bodies are ever MATCHed, and a `name` column
/// would cost (len − 2) postings per file.
///
/// `positions` is the opposite of
/// [`crate::config::ProcessingConfig::compact_text_index`]. Without them
/// (`detail=none`, the default) the table answers only single-token phrases,
/// so the search side asks for a term as the AND of its trigrams
/// (`search::prefilter::fts_literal`) and the full-text pass drops the
/// documents where they are not adjacent, which it can because text is always
/// stored. Measured on 1.1 GB of crate sources (`indexprobe cold`, then
/// `searchtime`), identical results either way:
///
/// | | positions | none |
/// |---|---|---|
/// | index | 1291 MiB | **219 MiB** |
/// | build | 37.4 s | **24.6 s** |
/// | written through the WAL | 4.1 GB | **0.7 GB** |
/// | candidates per true hit | 1 | 1.0–2x a word, 8–13x a phrase |
/// | warm search time | 1 | 0.9–1.8x a word, 2.8x a phrase |
///
/// The tokenizer is always plain `trigram`: every full-text query is built
/// from case-folded character triples, so a word tokenizer would drop the
/// substring, wildcard, fuzzy and regex candidates the verifier accepts, and
/// `case_sensitive 1` the case variants. `remove_diacritics` would only add
/// candidates that are dropped again: verification folds ASCII only.
pub fn fts_create_sql(positions: bool) -> String {
    format!(
        "CREATE VIRTUAL TABLE searchabletext USING fts5(\
            text, \
            tokenize='trigram', \
            content='', \
            contentless_delete=1{}\
        );",
        if positions { "" } else { ", detail=none" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain index has no cliff to stay above, and its ceiling is held flat
    /// by choice, for memory, so this must not grow with the corpus.
    #[test]
    fn a_plain_index_gets_the_same_ceiling_at_every_size() {
        for files in [0, 1_000, 200_000, 1_000_000, 50_000_000] {
            assert_eq!(
                recommended_search_cache_mib(files, false),
                SEARCH_CACHE_PLAIN_MIB,
                "{} files",
                files
            );
        }
    }

    #[test]
    fn a_keyed_index_is_clamped_at_both_ends() {
        assert_eq!(recommended_search_cache_mib(0, true), SEARCH_CACHE_MIN_MIB);
        assert_eq!(
            recommended_search_cache_mib(-1, true),
            SEARCH_CACHE_MIN_MIB,
            "a negative count is nonsense, not a reason to panic"
        );
        assert_eq!(
            recommended_search_cache_mib(i64::MAX, true),
            SEARCH_CACHE_MAX_MIB,
            "and an absurd one must not overflow into a small ceiling"
        );
    }

    /// Between the clamps it must track the corpus; a constant would satisfy
    /// every other test here.
    #[test]
    fn a_keyed_index_grows_with_the_corpus_between_the_clamps() {
        let small = recommended_search_cache_mib(300_000, true);
        let large = recommended_search_cache_mib(700_000, true);
        assert!(
            small < large,
            "300k wants {} MiB and 700k wants {} MiB",
            small,
            large
        );
        assert!(large <= SEARCH_CACHE_MAX_MIB);
    }

    /// The corpora `benches/search_perf.rs` measured, against the knee it
    /// found for each: 1.05x the `files` table, in whole MiB rounded up. Below
    /// the knee a keyed search ran 1.5–1.7x slower, so the recommendation must
    /// reach it.
    #[test]
    fn the_recommendation_clears_every_measured_knee() {
        for (files, knee_mib) in [(200_000, 25), (600_000, 73), (1_000_000, 121)] {
            let got = recommended_search_cache_mib(files, true);
            assert!(
                got >= knee_mib,
                "{} files: recommending {} MiB, under the measured knee of {} MiB",
                files,
                got,
                knee_mib
            );
        }
    }

    #[test]
    fn search_cache_kib_clamps_the_ceiling() {
        assert_eq!(search_cache_kib(64), 65536);
        assert_eq!(
            search_cache_kib(0),
            SEARCH_CACHE_MIN_MIB * 1024,
            "a zero must not reach SQLite, where it means its own default"
        );
        assert_eq!(
            search_cache_kib(999_999),
            SEARCH_CACHE_OVERRIDE_MAX_MIB * 1024,
            "nor must an absurd one"
        );
    }

    /// An explicit setting must be able to exceed the automatic cap: past ~1.6M
    /// files the derived value is capped below the measured knee, and the
    /// override is the only way to reach it.
    #[test]
    fn an_explicit_ceiling_may_exceed_the_automatic_cap() {
        let asked = SEARCH_CACHE_MAX_MIB * 2;
        assert_eq!(
            search_cache_kib(asked),
            asked * 1024,
            "{} MiB was asked for and must be applied verbatim",
            asked
        );
    }

    #[test]
    fn the_tokenizer_is_plain_trigram() {
        for positions in [true, false] {
            assert!(fts_create_sql(positions).contains("tokenize='trigram',"));
        }
    }

    #[test]
    fn positions_decide_the_detail_option() {
        assert!(!fts_create_sql(true).contains("detail"));
        assert!(fts_create_sql(false).contains(", detail=none)"));
    }
}
