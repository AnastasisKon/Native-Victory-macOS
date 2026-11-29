//! Who wrote the title memory a texture shows: `VICTORY_TRACE_TEXTURE_WRITERS=1`, off unless set.
//!
//! The host's own writers into title memory report what they wrote ([`wrote`]). Each time a
//! texture that was read before is read again, the sync asks this record which of them wrote its
//! memory since that earlier read, and whether the title mapped other pages there
//! ([`PoolTable::shown_signature`]), then counts the answer with whether the texture had changed
//! ([`count`]). Once a second the counts are logged (`texture writers in the last ..`).
//!
//! What none of the known writers explains is the title's own threads, the GPU through a buffer
//! over the texture's memory, or a file read straight into title memory; the write trap
//! (`VICTORY_TRAP_WRITES`) is what can tell those apart.

use std::collections::HashMap;
use std::sync::Mutex;

use super::memory::PoolTable;

/// The host writers into title memory this trace knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writer {
    /// A DirectStorage request whose destination is a title address.
    DirectStorageAddress = 0,
    /// A DirectStorage request whose destination is physical pages (`PAGE_DESTINATION`), at every
    /// title address that shows them.
    DirectStoragePages = 1,
}

const WRITERS: usize = 2;

/// The record's granularity: DirectStorage's page size.
/// shortcut: a write anywhere in a 64 KiB page counts for every texture in that page, so two small
/// textures sharing a page share their writes too.
const PAGE: usize = 64 << 10;

/// Whether the trace is on (`VICTORY_TRACE_TEXTURE_WRITERS`).
pub fn on() -> bool {
    env_set!("VICTORY_TRACE_TEXTURE_WRITERS")
}

/// The writes the known writers reported.
#[derive(Default)]
struct Record {
    /// Bumped at every reported write: what a [`Mark`] holds.
    seq: u64,
    /// 64 KiB page of title memory (address / `PAGE`) to the `seq` of each writer's last write there.
    pages: HashMap<usize, [u64; WRITERS]>,
    /// Writes and bytes each writer reported since the last log line: a trace whose writers report
    /// nothing reads as "neither" everywhere, and this tells that apart from writes that missed.
    reported: [(u64, u64); WRITERS],
}

impl Record {
    fn wrote(&mut self, at: usize, len: usize, writer: Writer) {
        let Some(end) = at.checked_add(len).filter(|_| len > 0) else {
            return;
        };
        let reported = &mut self.reported[writer as usize];
        reported.0 += 1;
        reported.1 += len as u64;
        self.seq += 1;
        for page in at / PAGE..end.div_ceil(PAGE) {
            self.pages.entry(page).or_default()[writer as usize] = self.seq;
        }
    }

    /// For each writer, whether it wrote some page of `[at, at + len)` after `seq`.
    fn written_after(&self, at: usize, len: usize, seq: u64) -> [bool; WRITERS] {
        let mut out = [false; WRITERS];
        let end = at.saturating_add(len.max(1));
        for page in at / PAGE..end.div_ceil(PAGE) {
            if let Some(last) = self.pages.get(&page) {
                for (o, &l) in out.iter_mut().zip(last) {
                    *o |= l > seq;
                }
            }
        }
        out
    }
}

static RECORD: Mutex<Option<Record>> = Mutex::new(None);

fn with_record<R>(f: impl FnOnce(&mut Record) -> R) -> R {
    f(RECORD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

/// `writer` wrote `[at, at + len)` of title memory. Nothing is kept unless the trace is on.
pub fn wrote(at: usize, len: usize, writer: Writer) {
    if on() {
        with_record(|r| r.wrote(at, len, writer));
    }
}

/// Where a texture's memory stood when it was read: the record's last write then, and what the
/// title mapped there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mark {
    seq: u64,
    shown: u64,
}

/// What changed a texture's memory between two reads, as far as this trace knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Found {
    /// The title mapped other pages (or none) somewhere in it.
    remapped: bool,
    /// Each known writer wrote some page of it ([`Writer`] order).
    wrote: [bool; WRITERS],
}

impl Found {
    /// 0: only the mapping changed; 1: only DirectStorage wrote; 2: both; 3: neither.
    fn class(self) -> usize {
        match (self.remapped, self.wrote.iter().any(|&w| w)) {
            (true, false) => 0,
            (false, true) => 1,
            (true, true) => 2,
            (false, false) => 3,
        }
    }
}

/// The mark of `[at, at + len)` now and, given the mark of its previous read, what changed it since.
/// Taken before the memory is read: a write landing during the read is counted again at the next
/// read, so a write can be counted twice, never missed.
pub(crate) fn mark(pools: &PoolTable, at: usize, len: usize, before: Option<Mark>) -> (Mark, Option<Found>) {
    let shown = pools.shown_signature(at as u64, len as u64);
    with_record(|r| {
        let found = before.map(|b| Found { remapped: b.shown != shown, wrote: r.written_after(at, len, b.seq) });
        (Mark { seq: r.seq, shown }, found)
    })
}

/// Reads of textures read before, summed until logged.
#[derive(Default)]
struct Tally {
    /// Textures and bytes.
    reads: u64,
    bytes: u64,
    /// By whether the texture had changed (1) or not (0), then by [`Found::class`].
    by_class: [[u64; 4]; 2],
    /// By whether it had changed, then by the DirectStorage destination kind that wrote it.
    by_writer: [[u64; WRITERS]; 2],
    /// By whether it had changed: those with memory that could not all be read.
    partial: [u64; 2],
}

impl Tally {
    fn add(&mut self, found: Found, changed: bool, partial: bool, bytes: usize) {
        let c = usize::from(changed);
        self.reads += 1;
        self.bytes += bytes as u64;
        self.by_class[c][found.class()] += 1;
        for (n, &w) in self.by_writer[c].iter_mut().zip(&found.wrote) {
            *n += u64::from(w);
        }
        self.partial[c] += u64::from(partial);
    }

    /// The log line, with what the writers reported meanwhile ([`Record::reported`]).
    fn line(&self, secs: f32, reported: [(u64, u64); WRITERS]) -> String {
        let [(address, address_bytes), (pages, pages_bytes)] = reported;
        let part = |c: usize| {
            let [remapped, stored, both, neither] = self.by_class[c];
            let [address, pages] = self.by_writer[c];
            format!(
                "{} {}: only the mapping changed {remapped}, only DirectStorage wrote {stored}, both {both}, \
                 neither {neither}; DirectStorage wrote to an address in {address} and to pages in {pages}; \
                 {} partly unreadable",
                self.by_class[c].iter().sum::<u64>(),
                if c == 1 { "had changed" } else { "had not" },
                self.partial[c],
            )
        };
        format!(
            "texture writers in the last {secs:.1} s: {} textures read again since an earlier read, {} MiB. {}. {}. \
             DirectStorage reported {address} writes to an address ({} MiB) and {pages} to pages ({} MiB) meanwhile. \
             (Neither: the title's threads, the GPU through a buffer, or a file read.)",
            self.reads,
            self.bytes >> 20,
            part(1),
            part(0),
            address_bytes >> 20,
            pages_bytes >> 20,
        )
    }
}

static TALLY: Mutex<Option<(std::time::Instant, Tally)>> = Mutex::new(None);

/// Counts one read of a texture read before, by what [`mark`] found and whether it had changed,
/// and logs the counts once a second.
pub(crate) fn count(found: Found, changed: bool, partial: bool, bytes: usize) {
    let mut tally = TALLY.lock().unwrap_or_else(|e| e.into_inner());
    let (since, t) = tally.get_or_insert_with(|| (std::time::Instant::now(), Tally::default()));
    t.add(found, changed, partial, bytes);
    if since.elapsed().as_secs() >= 1 {
        let reported = with_record(|r| std::mem::take(&mut r.reported));
        tracing::info!("{}", t.line(since.elapsed().as_secs_f32(), reported));
        *tally = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::memory::{PoolInfo, PoolObserver};

    #[test]
    fn a_write_counts_for_the_pages_it_reaches_after_the_mark() {
        let mut r = Record::default();
        r.wrote(3 * PAGE + 10, 2 * PAGE, Writer::DirectStoragePages);
        let seq = r.seq;
        // Pages 3, 4 and 5; not 2 or 6.
        assert_eq!(r.written_after(3 * PAGE, 1, 0), [false, true]);
        assert_eq!(r.written_after(5 * PAGE + PAGE - 1, 1, 0), [false, true]);
        assert_eq!(r.written_after(2 * PAGE, PAGE, 0), [false, false]);
        assert_eq!(r.written_after(6 * PAGE, PAGE, 0), [false, false]);
        // Not after its own mark.
        assert_eq!(r.written_after(3 * PAGE, 3 * PAGE, seq), [false, false]);
        r.wrote(4 * PAGE, 16, Writer::DirectStorageAddress);
        assert_eq!(r.written_after(3 * PAGE, 3 * PAGE, seq), [true, false]);
        // An empty write is no write.
        r.wrote(9 * PAGE, 0, Writer::DirectStorageAddress);
        assert_eq!(r.written_after(9 * PAGE, PAGE, 0), [false, false]);
        assert_eq!(r.reported, [(1, 16), (1, 2 * PAGE as u64)]);
    }

    #[test]
    fn mark_finds_a_remap_inside_the_texture_and_not_one_beside_it() {
        let t = PoolTable::default();
        let p = PoolInfo { id: 1, base: 0x1000_0000, len: 0x100_0000, memory_entry: None };
        t.pool_created(&p);
        t.mapped(0x7000_0000, 0x4_0000, &p, 0);
        let (before, found) = mark(&t, 0x7000_0000, 0x2_0000, None);
        assert_eq!(found, None, "a first read has nothing to compare with");
        // A page mapped past the texture's end: what it shows is the same.
        t.mapped(0x7002_0000, 0x1_0000, &p, 0x8_0000);
        let (_, found) = mark(&t, 0x7000_0000, 0x2_0000, Some(before));
        assert_eq!(found.map(|f| f.remapped), Some(false));
        // A page inside it now shows another pool page.
        t.mapped(0x7001_0000, 0x1_0000, &p, 0x9_0000);
        let (_, found) = mark(&t, 0x7000_0000, 0x2_0000, Some(before));
        assert_eq!(found.map(|f| f.remapped), Some(true));
    }

    #[test]
    fn the_tally_splits_reads_by_outcome_and_writer() {
        let mut t = Tally::default();
        let ds = Found { remapped: false, wrote: [false, true] };
        t.add(ds, true, true, 1 << 20);
        t.add(Found { remapped: true, wrote: [true, true] }, true, false, 1 << 20);
        t.add(Found::default(), false, false, 1 << 20);
        assert_eq!(t.by_class, [[0, 0, 0, 1], [0, 1, 1, 0]]);
        assert_eq!(t.by_writer, [[0, 0], [1, 2]]);
        assert_eq!(t.partial, [0, 1]);
        let line = t.line(1.0, [(5, 3 << 20), (7, 2 << 20)]);
        assert!(line.starts_with("texture writers in the last 1.0 s: 3 textures read again since an earlier read, 3 MiB. 2 had changed: only the mapping changed 0, only DirectStorage wrote 1, both 1, neither 0; DirectStorage wrote to an address in 1 and to pages in 2; 1 partly unreadable. 1 had not:"), "{line}");
        assert!(line.contains("DirectStorage reported 5 writes to an address (3 MiB) and 7 to pages (2 MiB) meanwhile."), "{line}");
    }
}
