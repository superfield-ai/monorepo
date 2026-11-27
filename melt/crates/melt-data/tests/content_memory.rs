//! A 200 MiB content is stored and read back byte for byte through the streaming API, and the reader's memory grows by
//! less than 16 MiB, against real Postgres (`docs/design/data.md`, "Large content in chunks").
//!
//! The measure is the heap: a counting allocator over the system one records the most bytes live at once. This file holds
//! one test, so nothing else in the process moves the count while it reads.

mod content_support;

use content_support::{byte_at, who, Env, Pattern};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let now = LIVE.fetch_add(by, SeqCst) + by;
    PEAK.fetch_max(now, SeqCst);
}

// SAFETY: every call goes to the system allocator unchanged. Only counters are added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(layout);
        if !p.is_null() {
            grew(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        LIVE.fetch_sub(layout.size(), SeqCst);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Count the new block while the old one is still live, as a move needs both.
        grew(new_size);
        let p = System.realloc(ptr, layout, new_size);
        LIVE.fetch_sub(if p.is_null() { new_size } else { layout.size() }, SeqCst);
        p
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Run `f` and return the most the heap grew above where it stood when `f` began.
fn heap_growth(f: impl FnOnce()) -> usize {
    let before = LIVE.load(SeqCst);
    PEAK.store(before, SeqCst);
    f();
    PEAK.load(SeqCst).saturating_sub(before)
}

const MIB: usize = 1024 * 1024;
const SIZE: u64 = 200 * MIB as u64;
const BOUND: usize = 16 * MIB;

#[test]
fn a_200_mib_content_streams_back_byte_for_byte_in_bounded_memory() {
    let env = Env::new();
    let id = env.store(SIZE, &mut Pattern { at: 0, size: SIZE }).unwrap();
    assert_eq!(
        env.count("select count(*)::text from entity_content_chunks"),
        200
    );

    // Everything the read allocates counts: opening it, and every chunk.
    let mut read = 0u64;
    let growth = heap_growth(|| {
        let mut reader = env.reg.open_content(&who(), &id, "body").unwrap().unwrap();
        assert_eq!(reader.size(), SIZE);
        while let Some(chunk) = reader.next_chunk().unwrap() {
            for &b in chunk.iter() {
                assert!(b == byte_at(read), "byte {read} differs");
                read += 1;
            }
        }
    });
    assert_eq!(read, SIZE);
    println!("reader heap growth: {growth} bytes for {SIZE} bytes of content");
    assert!(
        growth >= MIB,
        "the meter saw no chunk at all, so it measures nothing: {growth}"
    );
    assert!(growth < BOUND, "the reader grew by {growth} bytes");

    // The control: a reader that keeps what it reads is seen by the same meter.
    let kept = heap_growth(|| {
        let mut reader = env.reg.open_content(&who(), &id, "body").unwrap().unwrap();
        let mut held = Vec::new();
        for _ in 0..24 {
            held.push(reader.next_chunk().unwrap().unwrap());
        }
        assert_eq!(held.len(), 24);
    });
    assert!(kept > BOUND, "the meter missed 24 held chunks: {kept}");
}
