//! The writer's trigram tokenizer: FTS5's own, without the repeats.
//!
//! Under `detail=none` a document adds one posting per distinct trigram, but
//! FTS5 looks its hash table up once per occurrence, about ten times as often
//! in source code. [`install`] puts a filter between the built-in tokenizer
//! and FTS5 on one connection. Terms and postings come out the same, so any
//! connection may read or write the index without it. Only the token counts
//! (`%_docsize.sz` and the averages record) change, to distinct trigrams:
//! nothing reads them, and FTS5's `bm25()` and `rank` must not be used here.
//!
//! Measured (`indexprobe cold`, medians of 4 alternating pairs): 20k source
//! files 9.6 → 6.7 s of CPU and 12.1 → 8.8 s in all, 12k documentation files
//! 6.0 → 4.0 and 6.7 → 4.3; files under 300 bytes and Chinese, Japanese,
//! Korean and Russian text within noise. Tokenizing ASCII text here instead,
//! without the built-in, gained nothing more.

use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;
use std::sync::OnceLock;

use rusqlite::types::ToSqlOutput;
use rusqlite::{ffi, Connection};

type Token = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, c_int, c_int, c_int) -> c_int;
type Tokenize = unsafe extern "C" fn(
    *mut ffi::Fts5Tokenizer,
    *mut c_void,
    c_int,
    *const c_char,
    c_int,
    Option<Token>,
) -> c_int;

/// The built-in `xTokenize`, the same for every connection of the one SQLite
/// linked. The first value stays: a second [`install`] on a connection finds
/// [`tokenize`] under the name, and calling that from itself would not end.
static BUILT_IN: OnceLock<Tokenize> = OnceLock::new();

/// The ASCII trigrams already passed on for the current document: one bit per
/// 7+7+7-bit code, and the words that hold any, so that a reset costs what the
/// document used, not 256 KiB.
struct Seen {
    /// `1 << 16` words, so that every `u16` is an index.
    bits: Vec<u32>,
    touched: Vec<u16>,
}

impl Seen {
    fn new() -> Seen {
        Seen {
            bits: vec![0; 1 << 16],
            touched: Vec::new(),
        }
    }

    /// Whether ASCII `trigram` is new to this document.
    fn insert(&mut self, trigram: [u8; 3]) -> bool {
        let [a, b, c] = trigram.map(|byte| u32::from(byte & 0x7F));
        let code = a << 14 | b << 7 | c;
        let at = (code >> 5) as u16;
        let word = &mut self.bits[usize::from(at)];
        let bit = 1 << (code & 31);
        if *word & bit != 0 {
            return false;
        }
        if *word == 0 {
            self.touched.push(at);
        }
        *word |= bit;
        true
    }

    fn clear(&mut self) {
        for at in self.touched.drain(..) {
            self.bits[usize::from(at)] = 0;
        }
    }
}

thread_local! {
    static SEEN: RefCell<Seen> = RefCell::new(Seen::new());
}

/// One document's pass, which [`first_only`] gets as its context.
struct Pass<'a> {
    seen: &'a mut Seen,
    token: Token,
    ctx: *mut c_void,
}

/// Filter `trigram` on `conn`, a writer of a `detail=none` index: with
/// positions every repeat is data. Before the first statement that names
/// `searchabletext`, because FTS5 picks the tokenizer when it creates or
/// connects the table.
pub(super) fn install(conn: &Connection) -> Result<(), String> {
    const NAME: &CStr = c"trigram";
    let failed = |why: String| format!("Failed to filter the trigram tokenizer: {}", why);

    let mut api: *mut ffi::fts5_api = ptr::null_mut();
    let slot = (&raw mut api).cast::<c_void>().cast_const();
    conn.query_row(
        "SELECT fts5(?1)",
        [ToSqlOutput::Pointer((slot, c"fts5_api_ptr", None))],
        |_| Ok(()),
    )
    .map_err(|e| failed(e.to_string()))?;

    let mut user = ptr::null_mut();
    let mut tokenizer = ffi::fts5_tokenizer {
        xCreate: None,
        xDelete: None,
        xTokenize: None,
    };
    // SAFETY: a non-null `api` belongs to `conn`, which outlives this call.
    // FTS5 copies the name and `tokenizer`. `user` is what the built-in's
    // `xCreate` was registered with, and goes back to that same `xCreate`.
    let rc = unsafe {
        let methods = api.as_ref().map(|a| (a.xFindTokenizer, a.xCreateTokenizer));
        let Some((Some(find), Some(create))) = methods else {
            return Err(failed("no FTS5 API".to_string()));
        };
        match find(api, NAME.as_ptr(), &mut user, &mut tokenizer) {
            ffi::SQLITE_OK => {
                let Some(found) = tokenizer.xTokenize else {
                    return Err(failed("no built-in one".to_string()));
                };
                BUILT_IN.get_or_init(|| found);
                tokenizer.xTokenize = Some(tokenize);
                create(api, NAME.as_ptr(), user, &mut tokenizer, None)
            }
            rc => rc,
        }
    };
    match rc {
        ffi::SQLITE_OK => Ok(()),
        rc => Err(failed(format!("SQLite error {}", rc))),
    }
}

/// `xTokenize`. `tokenizer` is the built-in's own object, as `xCreate` and
/// `xDelete` are its own. A panic here or in [`first_only`] aborts at the
/// `extern "C"` edge; it never unwinds into SQLite.
unsafe extern "C" fn tokenize(
    tokenizer: *mut ffi::Fts5Tokenizer,
    ctx: *mut c_void,
    flags: c_int,
    text: *const c_char,
    len: c_int,
    token: Option<Token>,
) -> c_int {
    let (Some(&built_in), Some(next)) = (BUILT_IN.get(), token) else {
        return ffi::SQLITE_MISUSE;
    };
    // A query's repeats are part of its phrase.
    if flags != ffi::FTS5_TOKENIZE_DOCUMENT {
        // SAFETY: FTS5's own arguments, unchanged.
        return unsafe { built_in(tokenizer, ctx, flags, text, len, token) };
    }
    // FTS5's callback writes its hash table and never tokenizes, so the
    // borrow is not entered again.
    SEEN.with_borrow_mut(|seen| {
        let mut pass = Pass {
            seen,
            token: next,
            ctx,
        };
        let filtered = (&raw mut pass).cast();
        // SAFETY: as above; `pass` outlives the call, and only `first_only`
        // reads it.
        let rc = unsafe { built_in(tokenizer, filtered, flags, text, len, Some(first_only)) };
        // After an error too, or the next document would lack these.
        pass.seen.clear();
        rc
    })
}

/// `xToken`: pass on the first of each ASCII trigram and every other token. A
/// token is always three characters, so three bytes are three ASCII ones; the
/// others may repeat, since FTS5 ignores a repeat itself.
unsafe extern "C" fn first_only(
    ctx: *mut c_void,
    flags: c_int,
    text: *const c_char,
    len: c_int,
    start: c_int,
    end: c_int,
) -> c_int {
    // SAFETY: `ctx` is the `Pass` of the `tokenize` call this runs inside,
    // which nothing else uses meanwhile; `text` holds `len` bytes, and a
    // `[u8; 3]` needs no alignment.
    unsafe {
        let pass = &mut *ctx.cast::<Pass>();
        if len == 3 && !pass.seen.insert(text.cast::<[u8; 3]>().read()) {
            return ffi::SQLITE_OK;
        }
        (pass.token)(pass.ctx, flags, text, len, start, end)
    }
}

#[cfg(test)]
#[path = "trigram_tests.rs"]
mod tests;
