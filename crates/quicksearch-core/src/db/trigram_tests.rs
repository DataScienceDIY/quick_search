use rusqlite::types::Value;

use super::*;
use crate::config::ProcessingConfig;
use crate::db::open::{open_incremental_writer, open_or_recreate};
use crate::db::schema::fts_create_sql;
use crate::testutil::{Lcg, Scratch};

/// An empty full-text table on a connection of its own, filtered or stock.
fn table(positions: bool, filtered: bool) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    if filtered {
        install(&conn).unwrap();
    }
    conn.execute_batch(&fts_create_sql(positions)).unwrap();
    conn
}

fn insert(conn: &Connection, id: i64, text: &str) {
    conn.execute(
        "INSERT INTO searchabletext(rowid, text) VALUES (?1, ?2)",
        (id, text),
    )
    .unwrap();
}

fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |r| (0..columns).map(|i| r.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The documents matching `expr`, as FTS5 reads it.
fn matching(conn: &Connection, expr: &str) -> Vec<i64> {
    conn.prepare("SELECT rowid FROM searchabletext WHERE searchabletext MATCH ?1")
        .unwrap()
        .query_map([expr], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Everything FTS5 stores but its token counts: `%_docsize.sz` and the
/// averages record, which is `%_data` row 1.
fn stored(conn: &Connection) -> Vec<Vec<Vec<Value>>> {
    [
        "SELECT id, block FROM searchabletext_data WHERE id <> 1 ORDER BY id",
        "SELECT * FROM searchabletext_idx ORDER BY segid, term",
        "SELECT * FROM searchabletext_config ORDER BY k",
        "SELECT id, origin FROM searchabletext_docsize ORDER BY id",
    ]
    .map(|sql| rows(conn, sql))
    .to_vec()
}

/// A document of 0 to 400 pieces drawn to repeat trigrams across every case
/// the tokenizer treats apart: ASCII in both cases, characters that fold into
/// and out of ASCII, combining marks, wide characters and NUL.
fn document(lcg: &mut Lcg) -> String {
    const PIECES: &[&str] = &[
        "a", "b", "ab", "abc", "ABC", "aaaa", " ", "\n", "fn ", "the ", "The ", "é", "É",
        "e\u{301}", "\u{212A}", "k", "\u{17F}", "s", "İ", "ß", "日本", "語", "🦀", "\0", "~",
        "\u{7f}", "Ж", "ж",
    ];
    let pieces = lcg.next_u64() % 400;
    (0..pieces / (1 + lcg.next_u64() % 40))
        .map(|_| *lcg.pick(PIECES))
        .collect()
}

/// The same writes through the filter and without it leave the same index.
#[test]
fn a_filtered_index_is_the_stock_one() {
    for hashsize in [None, Some(20_000)] {
        let (stock, filtered) = (table(false, false), table(false, true));
        for conn in [&stock, &filtered] {
            if let Some(bytes) = hashsize {
                conn.execute(
                    "INSERT INTO searchabletext(searchabletext, rank) VALUES('hashsize', ?1)",
                    [bytes],
                )
                .unwrap();
            }
            let mut lcg = Lcg::new(0x7216);
            for batch in 0..12i64 {
                conn.execute_batch("BEGIN").unwrap();
                for i in 0..40 {
                    insert(conn, batch * 40 + i + 1, &document(&mut lcg));
                }
                // A replaced document and a deleted one, as an update leaves them.
                let old = (lcg.next_u64() % (batch as u64 * 40 + 40)) as i64 + 1;
                let delete = "DELETE FROM searchabletext WHERE rowid = ?1";
                conn.execute(delete, [old]).unwrap();
                insert(conn, old, &document(&mut lcg));
                conn.execute(delete, [batch * 40 + 7]).unwrap();
                conn.execute_batch("COMMIT").unwrap();
            }
            let merge = "INSERT INTO searchabletext(searchabletext, rank) VALUES('merge', 1000)";
            conn.execute(merge, []).unwrap();
            let check = "INSERT INTO searchabletext(searchabletext) VALUES('integrity-check')";
            conn.execute(check, []).unwrap();
        }
        assert_eq!(stored(&filtered), stored(&stock), "hashsize {hashsize:?}");
    }
}

/// How FTS5 counted one document of eight `a`s: as six trigrams, or as one.
fn counted_tokens(conn: &Connection) -> Value {
    conn.execute_batch("BEGIN").unwrap();
    insert(conn, 900, "aaaaaaaa");
    let mut counted = rows(
        conn,
        "SELECT hex(sz) FROM searchabletext_docsize WHERE id = 900",
    );
    conn.execute_batch("ROLLBACK").unwrap();
    counted.remove(0).remove(0)
}

/// Every connection that stores text filters it on a compact index, whichever
/// way it was opened, and none does with positions, where each repeat is data.
/// Installed too late, the filter does nothing and says nothing.
#[test]
fn each_text_writer_filters_a_compact_index_only() {
    for (compact, tokens) in [(true, "01"), (false, "06")] {
        let processing = ProcessingConfig {
            compact_text_index: compact,
            ..Default::default()
        };
        let (_dir, path) = Scratch::db("trigram-writers");
        let path = path.to_str().unwrap();
        for opened in ["created", "reopened"] {
            let conn = open_or_recreate(path, &processing).unwrap();
            let counted = counted_tokens(&conn);
            assert_eq!(counted, Value::Text(tokens.into()), "{opened}, {compact}");
        }
        let conn = open_incremental_writer(path).unwrap();
        let counted = counted_tokens(&conn);
        assert_eq!(
            counted,
            Value::Text(tokens.into()),
            "incremental, {compact}"
        );
        if !compact {
            insert(&conn, 1, "xabcabcabcx");
            assert_eq!(
                matching(&conn, "\"abcabcabc\""),
                [1],
                "a phrase that repeats"
            );
        }
    }
}

/// A query is not a document: its repeats reach FTS5, which refuses a phrase
/// of several tokens under `detail=none` as it does without the filter.
#[test]
fn a_query_keeps_its_repeats() {
    let count = |conn: &Connection| {
        let sql = "SELECT count(*) FROM searchabletext WHERE searchabletext MATCH 'aaaa'";
        conn.query_row(sql, [], |r| r.get::<_, i64>(0))
            .unwrap_err()
            .to_string()
    };
    assert_eq!(count(&table(false, true)), count(&table(false, false)));
}

#[test]
fn a_second_install_changes_nothing() {
    let conn = table(false, true);
    install(&conn).unwrap();
    insert(&conn, 1, "abcabc");
    assert_eq!(matching(&conn, "\"abc\""), [1]);
    assert_eq!(matching(&conn, "\"cab\""), [1]);
}

#[test]
fn a_document_does_not_hide_the_next_ones_trigrams() {
    let conn = table(false, true);
    for id in 1..=3 {
        insert(&conn, id, "abc");
    }
    assert_eq!(matching(&conn, "\"abc\""), [1, 2, 3]);
}

#[test]
fn seen_tells_every_ascii_trigram_apart() {
    let mut seen = Seen::new();
    for round in 0..2 {
        for code in 0..1u32 << 21 {
            let trigram = [code >> 14, code >> 7 & 0x7F, code & 0x7F].map(|b| b as u8);
            assert!(seen.insert(trigram), "round {round}: {trigram:?}");
        }
        assert!(!seen.insert([0x7F; 3]));
        assert_eq!(seen.touched.len(), 1 << 16, "each word once");
        seen.clear();
        assert!(seen.bits.iter().all(|&word| word == 0));
    }
}
