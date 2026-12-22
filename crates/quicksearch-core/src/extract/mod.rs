//! Content extractors: the searchable text of a file. Each module reads one
//! family of formats; [`format_of`] picks it from the MIME, decided once
//! upstream in [`crate::mime::guess_mime_from_head`].

use std::fs::{File, Metadata};
use std::path::Path;

mod audio;
mod office;
mod ole;
mod pdf;
pub(crate) mod plaintext;
mod rtf;
pub mod sandbox;

/// The string reason is stored on the file row, so extractors should surface
/// human-readable messages.
pub type ExtractError = String;

/// The error of an extraction a stop cut short
/// ([`sandbox::kill_sandbox_children`]), or whose sandbox child could not be
/// spawned, limited or reaped: not a verdict on the file, so its row stays pending
/// ([`crate::file_handling::ContentOutcome::Cancelled`]). No extractor's own
/// failure reads like this, in a sandbox child or out of one.
pub const CANCELLED: &str = "extraction cancelled by a stop";

/// The ceilings one extraction works under, read from the config once per
/// worker. They follow the settings that already bound the work: the content
/// pass never offers a file above `maximum_text_file_size`, and the caller
/// discards text past `maximum_text_size`, so any higher ceiling would only
/// raise the worst case a worker, times the pool size, can reach.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Largest file body an extractor opens: [`open_for_extract`] refuses a
    /// longer file, and RTF and PDF read through `take(read)`, which catches
    /// a file that grew after the check or whose `fstat` lies (procfs reports
    /// zero). Plaintext reads at most twice `text` of it, sized from the
    /// `fstat`.
    pub read: usize,
    /// Largest text an extraction may produce. The caller truncates past
    /// this, so extractors stop here.
    pub text: usize,
    /// Largest a single zip member (OOXML, ODF) may inflate to. A zip
    /// declares its sizes, but reading follows the deflate stream, so this
    /// and [`Limits::container`] are the only bounds on a crafted archive.
    /// Reaching it truncates the member, keeping the text read before the
    /// cut, as reaching [`Limits::text`] does. It also bounds an `.xls`
    /// shared-string table, which is cut there the same way. PDF streams and
    /// the other OLE streams are not bounded by it; their formats parse in
    /// the [`sandbox`], whose child's memory limit is what bounds them.
    pub inflate: usize,
    /// Largest a whole zip container may inflate to across every member it
    /// reads: a deck's slides and notes, a workbook's sheets and its
    /// shared-string table, a document's body and notes. Each member opened
    /// is charged its compressed size on top, at least a fixed fee, so a
    /// container of empty members, or of central-directory entries naming one
    /// body many times, is bounded too, however little that body inflates to.
    /// Reaching it stops the extraction as [`Limits::text`] does: nothing
    /// checks the stop flag inside a file, so this bounds how long one
    /// archive can hold a worker.
    pub container: usize,
}

/// Headroom between the text kept and the markup carrying it. Prose arrives
/// as several times its text in XML (runs, properties and namespaces), but a
/// sheet of numbers carries tens of bytes of markup per byte of text, and a
/// slide of pictures is markup alone, so real documents do reach the cap;
/// they are truncated there, not failed.
const INFLATE_FACTOR: usize = 16;

/// Absolute ceiling on [`Limits::inflate`], whatever `maximum_text_size` is
/// set to, and the whole of [`Limits::container`]. Members are streamed, not
/// held: what a worker holds is quick-xml's event buffer, which grows to the
/// longest event (a text run, a tag), up to this. The pools multiply that
/// (up to 64 workers, one pool per root), so it cannot scale freely with a
/// setting.
const MAX_INFLATE: usize = 64 * 1024 * 1024;

impl Limits {
    pub fn for_config(config: &crate::config::Config) -> Limits {
        Limits::new(
            usize::try_from(config.processing.maximum_text_file_size).unwrap_or(usize::MAX),
            config.processing.maximum_text_size,
        )
    }

    /// The limits for a `read` and a `text` ceiling; the rest follow from
    /// `text`, which is how a sandbox child rebuilds its parent's from two
    /// arguments.
    fn new(read: usize, text: usize) -> Limits {
        let text = text.max(1);
        Limits {
            read,
            text,
            inflate: text.saturating_mul(INFLATE_FACTOR).min(MAX_INFLATE),
            container: MAX_INFLATE,
        }
    }
}

/// Buffers one worker reuses for every file it handles. Each keeps the
/// capacity the largest file so far needed. The extracted text is not here:
/// it crosses a channel to the writer.
///
/// Sized lazily: `maximum_text_file_size` clamps at 4 GiB
/// ([`crate::config::Config::clamp_out_of_range`]), so reserving it eagerly
/// would let a ceiling nobody reaches allocate per worker.
pub struct Scratch {
    /// The head bytes a walk worker hashes and sniffs each file from.
    head: Vec<u8>,
    /// One whole file, for a parser that will not take a reader; cleared
    /// before each fill. Grows to the largest file the worker has met and
    /// stays there.
    bytes: Vec<u8>,
    /// quick-xml's per-event buffer.
    events: Vec<u8>,
    /// XLSX's shared-string table, cleared between files (only the slot
    /// array is kept).
    strings: Vec<String>,
    limits: Limits,
    /// Read when the scratch was made: a sandbox child spawned through it
    /// dies at once if a kill ran since ([`sandbox::KillMark`]).
    kills: sandbox::KillMark,
}

impl Scratch {
    /// Made before the owner's loop and its first stop check, which is what
    /// lets a stop reach its sandbox children ([`sandbox::KillMark`]).
    pub fn new(config: &crate::config::Config) -> Scratch {
        Scratch::since(config, sandbox::KillMark::now())
    }

    /// [`Scratch::new`] under a mark read earlier, before a stop check that
    /// came before this scratch.
    pub fn since(config: &crate::config::Config, kills: sandbox::KillMark) -> Scratch {
        Scratch::with_limits(Limits::for_config(config), kills)
    }

    fn with_limits(limits: Limits, kills: sandbox::KillMark) -> Scratch {
        Scratch {
            head: Vec::new(),
            bytes: Vec::new(),
            events: Vec::new(),
            strings: Vec::new(),
            limits,
            kills,
        }
    }

    /// The head buffer, to be read into, reused across files. The caller
    /// sizes it ([`crate::file_handling::get_file_hash`] does).
    pub(crate) fn head_buffer(&mut self) -> &mut Vec<u8> {
        &mut self.head
    }

    pub(crate) fn head(&self) -> &[u8] {
        &self.head
    }
}

/// Run `f`, turning a panic into an [`ExtractError`] naming the file and
/// carrying the panic's message. The extractors drive third-party parsers
/// over bytes chosen by whoever wrote the file, and several are documented
/// to panic on malformed input.
fn contain_panic(
    path: &Path,
    f: impl FnOnce() -> Result<String, ExtractError>,
) -> Result<String, ExtractError> {
    crate::contained(f)
        .unwrap_or_else(|m| Err(format!("extractor panicked on {}: {}", path.display(), m)))
}

/// Open `path` for an extractor: a regular file no longer than `read`
/// ([`Limits::read`]), or an error before a byte is read. A FIFO, a device,
/// or a link to one is refused without blocking
/// ([`crate::platform::open_regular_file`]), so a pending file swapped for a
/// link to `/dev/zero` cannot hold a worker; and no link is followed
/// ([`crate::platform::open_indexed_file`]). The `Metadata` is the opened
/// file's own.
pub(crate) fn open_for_extract(path: &Path, read: usize) -> Result<(File, Metadata), ExtractError> {
    let (file, meta) = crate::platform::open_indexed_file(path)
        .map_err(|e| format!("open {}: {}", path.display(), e))?;
    if meta.len() > read as u64 {
        return Err(format!(
            "{} is {} bytes, over the {}-byte read limit",
            path.display(),
            meta.len(),
            read
        ));
    }
    Ok((file, meta))
}

/// The parser a MIME names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Rtf,
    Plaintext,
    Pdf,
    Audio,
    Ole(ole::Parser),
    Office(office::Parser),
}

impl Format {
    /// Whether the format is parsed in a [`sandbox`] child, once the binary
    /// enables one: those parsed mostly by third-party code (cfb, lopdf,
    /// lofty) that can overflow the stack or allocate without bound. The
    /// rest are first-party, budgeted parsers, run in the caller's thread.
    fn sandboxed(self) -> bool {
        matches!(self, Format::Ole(_) | Format::Pdf | Format::Audio)
    }
}

/// The format of `mime`, matched case-insensitively; `None` for one whose
/// files hold no text to extract. The folding is on the stack: this runs
/// several times per indexed file.
///
/// Order matters: RTF precedes plaintext, which claims every `text/*` and
/// would keep `text/rtf` as raw control words; plaintext precedes audio
/// because it claims the playlist MIMEs, whose text is worth more than their
/// tags. Images but SVG have no format: leaving `image/*` out records them
/// `STATE_NA` at walk time and keeps the content pass from opening them.
pub(crate) fn format_of(mime: &str) -> Option<Format> {
    Some(match crate::mime::LowerMime::new(mime).as_str() {
        "application/rtf" | "text/rtf" => Format::Rtf,
        m if m.starts_with("text/") || plaintext::EXTRA_TEXT_MIMES.contains(&m) => {
            Format::Plaintext
        }
        "application/pdf" => Format::Pdf,
        m if m.starts_with("audio/") => Format::Audio,
        // One MIME for all of a legacy format's names (.doc/.dot/.wbk/.wiz,
        // .xls/.xlt/.xla/.xlk, .ppt/.pps/.pot/.ppa/.pwz). `.xll` (a DLL) and
        // `.slk` (SYLK text) share Excel's and fail as no compound file.
        "application/msword" => Format::Ole(ole::Parser::Doc),
        "application/vnd.ms-excel" => Format::Ole(ole::Parser::Xls),
        "application/vnd.ms-powerpoint" => Format::Ole(ole::Parser::Ppt),
        m => Format::Office(office::parser_for(m)?),
    })
}

/// Whether [`extract`] has a format for `mime`, without touching the file, so
/// the walk can decide a row's `content_state` up front.
pub fn supports(mime: &str) -> bool {
    format_of(mime).is_some()
}

/// The searchable text of the file at `path`, read as `mime`; `Ok(None)` when
/// no format claims the MIME. An [`ExtractError`] marks the file's content
/// state failed, so a scheduled run leaves it for a day
/// ([`crate::db::repo::FAILED_RETRY_SECS`]). Empty text is fine: filename
/// search still works. The caller truncates at [`Limits::text`], so a parser
/// stops once it has that much.
///
/// A panicking parser becomes an `Err` here, at the boundary, so no caller
/// can forget to contain it: a walk worker's panic would cost the root its
/// content pass, the live watcher's every displayed row. A stack overflow
/// or a failed allocation aborts rather than unwinding: under
/// [`sandbox::enable_sandbox`] it aborts a sandboxed format's child,
/// which records the file Failed.
pub fn extract(
    path: &Path,
    mime: &str,
    scratch: &mut Scratch,
) -> Result<Option<String>, ExtractError> {
    extract_where(path, mime, scratch, sandbox::sandbox_exe())
}

/// [`extract`] in this process, whatever the sandbox: what a sandbox child
/// runs, and what its text is compared with in tests.
pub fn extract_in_process(
    path: &Path,
    mime: &str,
    scratch: &mut Scratch,
) -> Result<Option<String>, ExtractError> {
    extract_where(path, mime, scratch, None)
}

/// [`extract`], parsing a sandboxed format in a child of `sandbox` when there
/// is one.
fn extract_where(
    path: &Path,
    mime: &str,
    scratch: &mut Scratch,
    sandbox: Option<&Path>,
) -> Result<Option<String>, ExtractError> {
    let Some(format) = format_of(mime) else {
        return Ok(None);
    };
    let limits = scratch.limits;
    match sandbox.filter(|_| format.sandboxed()) {
        Some(exe) => sandbox::extract_in_child(exe, path, mime, limits, scratch.kills),
        None => contain_panic(path, || match format {
            Format::Rtf => rtf::extract(path, scratch),
            Format::Plaintext => plaintext::extract(path, limits),
            Format::Pdf => pdf::extract(path, limits),
            Format::Audio => audio::extract(path, limits),
            Format::Ole(parser) => ole::extract(path, parser, limits),
            Format::Office(parser) => office::extract(path, parser, scratch),
        }),
    }
    .map(Some)
}

/// [`extract`] from bytes that are the file's *entire* contents, already in
/// memory at walk time; keeps the text consistent with the size, mtime and
/// hash read alongside it. `None` means "leave this to the content pass".
/// `path` only names the file in failures; nothing here may open it.
///
/// No [`Scratch`]: `head` is itself the walk worker's reused buffer, so taking
/// both would hold two borrows of the same thing.
pub fn extract_complete_head(
    path: &Path,
    mime: &str,
    head: &[u8],
) -> Option<Result<String, ExtractError>> {
    let parse: fn(&[u8], &Path) -> Result<String, ExtractError> = match format_of(mime)? {
        // No text limit: a head is at most `hash_length` (1 MiB), its text at
        // most three times that, and the caller truncates.
        Format::Rtf => |head, path| rtf::parse(head, path, usize::MAX),
        Format::Plaintext => crate::textenc::decode_borrowed_text,
        // A container is read by seeking, and a sandboxed format parsed here
        // would bypass its child.
        Format::Pdf | Format::Audio | Format::Ole(_) | Format::Office(_) => return None,
    };
    // A panic is a failure charged to this file, not a deferral to the
    // content pass, which would meet the same panic.
    Some(contain_panic(path, || parse(head, path)))
}

/// [`extract`] under `config`'s limits with a [`Scratch`] of its own. For
/// tests, `tests/` and quicksearch-mcp's included: anything in a pool owns a
/// [`Scratch`], or it pays per-file allocations.
#[doc(hidden)]
pub fn extract_to_string(
    path: &Path,
    mime: &str,
    config: &crate::config::Config,
) -> Result<Option<String>, ExtractError> {
    extract(path, mime, &mut Scratch::new(config))
}

/// How long one extraction may run on [`on_worker`] before its test fails as
/// a hang. The PDF budget tests spend the whole work budget, about 8 s an
/// extraction in a debug build, more on a loaded machine.
const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(60);

/// Run `f` on a [`crate::platform::spawn_worker`] thread, the stack the
/// indexer extracts on, failing if it has not finished within [`WATCHDOG`]:
/// a hang fails its test instead of wedging the run, and its thread is
/// abandoned. For the extractor tests that feed hostile input. Public and
/// `#[doc(hidden)]` rather than `#[cfg(test)]`, as [`crate::testutil`] is:
/// `tests/extract_fuzz.rs` is a separate compilation unit.
#[doc(hidden)]
pub fn on_worker<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    use std::sync::mpsc::RecvTimeoutError;

    let (tx, rx) = std::sync::mpsc::channel();
    crate::platform::spawn_worker("qs-extract-test", move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(WATCHDOG) {
        Ok(value) => value,
        Err(RecvTimeoutError::Timeout) => panic!("still extracting after {:?}", WATCHDOG),
        Err(RecvTimeoutError::Disconnected) => panic!("the extraction worker panicked"),
    }
}

/// Raw deflate data inflating to `body` (at most 64 KiB) behind `padding`
/// empty stored blocks: 5 bytes of input each that inflate to nothing, the
/// shape of a stream whose encoded size dwarfs what it decodes to.
#[cfg(test)]
fn padded_deflate(body: &[u8], padding: usize) -> Vec<u8> {
    let len = u16::try_from(body.len()).expect("one stored block");
    // A stored block: a byte holding BFINAL and BTYPE 00, then LEN and its
    // complement, then LEN bytes.
    let mut data = [0, 0, 0, 0xFF, 0xFF].repeat(padding);
    data.push(1);
    data.extend_from_slice(&len.to_le_bytes());
    data.extend_from_slice(&(!len).to_le_bytes());
    data.extend_from_slice(body);
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An extractor opens its file through no link: one swapped in since the file was
    /// listed, at the file itself or (on Linux) at a folder of its path, leads to another
    /// file, whose text would be indexed under this one's name.
    #[test]
    #[cfg(unix)]
    fn a_file_is_opened_for_extraction_through_no_link() {
        let dir = crate::testutil::scratch_dir_canonical("extract-link");
        crate::testutil::touch(&dir.join("other").join("theirs.txt"), b"their words");
        std::os::unix::fs::symlink(dir.join("other").join("theirs.txt"), dir.join("mine.txt"))
            .unwrap();
        assert!(
            open_for_extract(&dir.join("mine.txt"), 1 << 20).is_err(),
            "a link at the file"
        );
        #[cfg(target_os = "linux")]
        {
            std::os::unix::fs::symlink(dir.join("other"), dir.join("sub")).unwrap();
            assert!(
                open_for_extract(&dir.join("sub").join("theirs.txt"), 1 << 20).is_err(),
                "a link at a folder of its path"
            );
        }
        assert!(open_for_extract(&dir.join("other").join("theirs.txt"), 1 << 20).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn complete_head_extraction_reads_only_formats_that_need_no_file() {
        let head = |mime, bytes: &[u8]| extract_complete_head(Path::new("/tmp/x"), mime, bytes);

        assert_eq!(head("text/plain", b"hello"), Some(Ok("hello".to_string())));

        // A container is read by seeking, and a sandboxed format belongs in
        // its child.
        assert_eq!(head("application/pdf", b"%PDF-1.4"), None);
        assert_eq!(head("audio/mpeg", b"ID3"), None);
        assert_eq!(head("application/msword", b"\xd0\xcf\x11\xe0"), None);
        assert_eq!(head("application/vnd.oasis.opendocument.text", b"PK"), None);

        assert_eq!(head("image/png", b"\x89PNG"), None);
        assert_eq!(head("application/x-nonesuch", b".."), None);
    }

    #[test]
    fn complete_head_extraction_matches_the_on_disk_dispatch() {
        // Or a file's text would depend on which pass happened to handle it.
        let p = Path::new("/tmp/whatever");
        for mime in [
            "text/plain",
            "TEXT/PLAIN",
            "application/json",
            "application/x-sql",
        ] {
            assert!(
                extract_complete_head(p, mime, b"x").is_some(),
                "{} should extract from a head",
                mime
            );
        }
        for mime in ["application/rtf", "text/rtf"] {
            assert!(
                extract_complete_head(p, mime, br"{\rtf1 x}").is_some(),
                "{} should extract from a head",
                mime
            );
        }
    }

    #[test]
    fn text_rtf_reaches_the_rtf_extractor_not_plaintext() {
        let p = Path::new("/tmp/whatever.rtf");
        let out = extract_complete_head(p, "text/rtf", br"{\rtf1\ansi Hello {\b World}}")
            .expect("claimed")
            .expect("parsed");
        assert_eq!(out, "Hello World");
    }

    #[test]
    fn supports_agrees_with_extract_dispatch() {
        // The two must agree for every MIME, or the walk would write a
        // content state the content pass then contradicts. The path does not
        // exist, so a claimed MIME surfaces as `Err`, not `Ok(None)`.
        let missing = Path::new("/nonexistent/quicksearch-supports-probe");
        for mime in [
            "text/plain",
            "TEXT/PLAIN",
            "text/x-rust",
            "application/json",
            "APPLICATION/PDF",
            "application/pdf",
            "audio/mpeg",
            "Image/JPEG",
            "application/msword",
            "application/vnd.oasis.opendocument.text",
            "video/mp4",
            "application/zip",
            "application/x-executable",
            "application/octet-stream",
            "",
        ] {
            let claimed = !matches!(
                extract_to_string(missing, mime, &crate::config::Config::default()),
                Ok(None)
            );
            assert_eq!(
                supports(mime),
                claimed,
                "supports and extract disagree about {:?}",
                mime
            );
        }
    }

    #[test]
    fn images_are_not_claimed_by_any_extractor() {
        for mime in ["image/jpeg", "image/png", "Image/JPEG", "image/tiff"] {
            assert!(!supports(mime), "{} should be unclaimed", mime);
        }
    }

    #[test]
    fn each_mime_names_its_format() {
        for (mime, format) in [
            ("text/rtf", Some(Format::Rtf)),
            ("Application/RTF", Some(Format::Rtf)),
            ("text/plain", Some(Format::Plaintext)),
            ("text/x-rust", Some(Format::Plaintext)),
            ("application/json", Some(Format::Plaintext)),
            ("application/x-sh", Some(Format::Plaintext)),
            ("image/svg+xml", Some(Format::Plaintext)),
            ("audio/x-mpegurl", Some(Format::Plaintext)),
            ("message/rfc822", Some(Format::Plaintext)),
            // Never emitted by any MIME source; removed as dead.
            ("application/x-shellscript", None),
            ("APPLICATION/PDF", Some(Format::Pdf)),
            ("audio/mpeg", Some(Format::Audio)),
            ("audio/flac", Some(Format::Audio)),
            ("application/msword", Some(Format::Ole(ole::Parser::Doc))),
            (
                "application/vnd.oasis.opendocument.text",
                Some(Format::Office(office::Parser::OdfText)),
            ),
            ("application/zip", None),
            ("video/mp4", None),
        ] {
            assert_eq!(format_of(mime), format, "{mime}");
        }
    }

    /// A parser's panic is a failure that names the file and says what went
    /// wrong.
    #[test]
    fn a_contained_panic_names_the_file_and_carries_the_message() {
        let got = contain_panic(Path::new("/x/bad.pdf"), || panic!("bad xref"));
        assert_eq!(
            got.unwrap_err(),
            "extractor panicked on /x/bad.pdf: bad xref"
        );
    }

    /// One MIME per extractor, each of which opens the file itself.
    const OPENING: [&str; 6] = [
        "text/plain",
        "application/rtf",
        "application/pdf",
        "application/msword",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "audio/mpeg",
    ];

    /// `path` read as `mime` under `config`'s limits, on a watched worker: an
    /// open or a read that blocks fails the test.
    fn extract_watched(
        path: &Path,
        mime: &'static str,
        config: crate::config::Config,
    ) -> Result<Option<String>, ExtractError> {
        let path = path.to_path_buf();
        on_worker(move || extract_to_string(&path, mime, &config))
    }

    /// A FIFO blocks an open for reading until a writer comes: refused
    /// before that, whatever the MIME says.
    #[cfg(unix)]
    #[test]
    fn a_fifo_fails_fast_for_every_extractor() {
        use std::os::unix::ffi::OsStrExt;

        let dir = crate::testutil::scratch_dir("extract-fifo");
        for (i, mime) in OPENING.into_iter().enumerate() {
            let fifo = dir.join(format!("fifo{i}"));
            let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            let err =
                extract_watched(&fifo, mime, crate::config::Config::default()).expect_err(mime);
            assert!(err.contains("not a regular file"), "{mime}: {err}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A pending PDF swapped for a link to `/dev/zero`: lopdf would read it
    /// forever. The link is refused at the open, before a byte is read.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_device_fails_fast() {
        let dir = crate::testutil::scratch_dir("extract-dev-zero");
        let link = dir.join("x.pdf");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        let err = extract_watched(&link, "application/pdf", crate::config::Config::default())
            .expect_err("a device is not a document");
        assert!(
            err.starts_with(&format!("open {}: ", link.display())),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Every extractor refuses a file over `maximum_text_file_size` at open,
    /// before reading a byte, and says why.
    #[test]
    fn a_file_over_the_read_limit_fails_with_its_size() {
        let mut config = crate::config::Config::default();
        config.processing.maximum_text_file_size = 16;
        let dir = crate::testutil::scratch_dir("extract-over-read");
        let path = dir.join("big");
        std::fs::write(&path, [b'x'; 64]).unwrap();
        for mime in OPENING {
            let err = extract_watched(&path, mime, config.clone()).expect_err(mime);
            assert!(
                err.contains("is 64 bytes, over the 16-byte read limit"),
                "{mime}: {err}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A sandbox child that cannot be spawned (descriptors, processes or
    /// memory ran out; here, a binary that is not there) has not judged the
    /// file: the extraction reads as cancelled, which leaves the row pending,
    /// not failed. Only the sandboxed formats get there: the others open the
    /// file in this process, which is not there either.
    #[test]
    fn a_sandbox_child_that_cannot_spawn_leaves_its_file_unjudged() {
        const SANDBOXED: [&str; 3] = ["application/pdf", "application/msword", "audio/mpeg"];
        let mut scratch = Scratch::new(&crate::config::Config::default());
        for mime in OPENING {
            let reason = extract_where(
                Path::new("/nonexistent/quicksearch-sandboxed"),
                mime,
                &mut scratch,
                Some(Path::new("/nonexistent/quicksearch-no-such-binary")),
            )
            .expect_err(mime);
            if SANDBOXED.contains(&mime) {
                assert_eq!(reason, CANCELLED, "{mime}");
            } else {
                assert!(reason.contains("open /nonexistent/"), "{mime}: {reason}");
            }
        }
    }
}
