//! `APOProcess` runs on audiodg's real-time thread: an allocation there can
//! take a heap lock and glitch every application's microphone. This test
//! links the APO in-process (rlib), counts every allocation made on the
//! test thread while `APOProcess` runs, and walks each path of the real-time
//! code: no producer, playing, muted voice and new gain, dead producer, a
//! lost slot taken back, every slot taken, a stream that claims its slot
//! late, and an integer stream that only passes through.
#![cfg(windows)]
#![allow(unsafe_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use common::{factory, float, pcm16, Apo, ProducerSection};
use lc_mic_ring::{
    header_layout, produce, set_gain, set_voice_muted, Reader, MAX_READERS, PRODUCER_TIMEOUT_MS,
    READER_TIMEOUT_MS,
};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::Apo::BUFFER_VALID;

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

fn note() {
    if ARMED.try_with(Cell::get).unwrap_or(false) {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note();
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations made by `calls` runs of `process` (armed only around it).
fn allocations(calls: usize, mut process: impl FnMut()) -> u64 {
    COUNT.with(|c| c.set(0));
    for _ in 0..calls {
        ARMED.with(|a| a.set(true));
        process();
        ARMED.with(|a| a.set(false));
    }
    COUNT.with(Cell::get)
}

/// Index of field `name` of reader slot `slot` in `View::fields` order.
fn field(name: &str, slot: usize) -> usize {
    header_layout()
        .iter()
        .enumerate()
        .filter(|(_, (n, _))| *n == name)
        .nth(slot)
        .map(|(index, _)| index)
        .unwrap()
}

#[test]
fn the_real_time_path_never_allocates() {
    let _registry = common::TestRegistry::new();
    let name = common::use_test_section();
    let factory = factory(lc_mic_apo::DllGetClassObject);
    let apo = Apo::plain(&factory);
    apo.initialize();
    assert_eq!(apo.lock(&float(48_000, 2), 480), S_OK);
    let section = ProducerSection::open(name).expect("the APO created its section");
    let view = section.view();
    let input = vec![0.1f32; 960];
    let mut output = vec![0f32; 960];
    let mut run = |apo: &Apo| apo.process(&input, &mut output, 2, BUFFER_VALID);

    assert_eq!(
        allocations(50, || {
            run(&apo);
        }),
        0,
        "no producer"
    );

    let mut playing = |apo: &Apo| {
        produce(&view, common::now_ms(), 4_800, true, || 0.2);
        allocations(1, || {
            run(apo);
        })
    };
    let total: u64 = (0..100).map(|_| playing(&apo)).sum();
    assert_eq!(total, 0, "producer playing");

    set_voice_muted(&view, true);
    set_gain(&view, 0.5);
    let total: u64 = (0..100).map(|_| playing(&apo)).sum();
    assert_eq!(total, 0, "voice muted, gain ramp");
    set_voice_muted(&view, false);

    std::thread::sleep(Duration::from_millis(PRODUCER_TIMEOUT_MS + 50));
    assert_eq!(
        allocations(50, || {
            run(&apo);
        }),
        0,
        "dead producer"
    );

    // Another reader steals the slot: the APO takes a free one back.
    let fields = view.fields();
    let ours = (0..MAX_READERS)
        .find(|&i| fields[field("lease", i)].load() != 0)
        .expect("the APO holds a slot");
    fields[field("lease", ours)].store(0xdead);
    fields[field("heartbeat_ms", ours)].store(common::now_ms());
    assert_eq!(
        allocations(10, || {
            run(&apo);
        }),
        0,
        "slot taken back"
    );

    // Every slot held by a live reader: the APO passes and keeps trying.
    let squatters: Vec<Reader> = (0..MAX_READERS)
        .filter_map(|_| Reader::claim(&view, common::now_ms(), 48_000, 2))
        .collect();
    let ours = (0..MAX_READERS)
        .find(|&i| !squatters.iter().any(|r| r.slot() == i))
        .unwrap_or(0);
    fields[field("lease", ours)].store(0xbeef);
    fields[field("heartbeat_ms", ours)].store(common::now_ms());
    assert_eq!(
        allocations(10, || {
            run(&apo);
        }),
        0,
        "no slot left"
    );
    assert_eq!(apo.unlock(), S_OK);

    // A stream locked while every slot is live claims one later, from the
    // real-time path.
    for i in 0..MAX_READERS {
        fields[field("lease", i)].store(0x1000 + i as u64);
        fields[field("heartbeat_ms", i)].store(common::now_ms());
    }
    let late = Apo::plain(&factory);
    assert_eq!(late.lock(&float(48_000, 2), 480), S_OK);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(
        allocations(5, || {
            run(&late);
        }),
        0,
        "claim retried, slots still live"
    );
    std::thread::sleep(Duration::from_millis(READER_TIMEOUT_MS + 100));
    assert_eq!(
        allocations(5, || {
            run(&late);
        }),
        0,
        "claim retried, slot free"
    );
    assert_eq!(late.unlock(), S_OK);

    // Integer streams only copy.
    let int_apo = Apo::plain(&factory);
    assert_eq!(int_apo.lock(&pcm16(48_000, 2), 480), S_OK);
    let bytes_in = vec![1u8; 480 * 4];
    let mut bytes_out = vec![0u8; 480 * 4];
    let copies = allocations(50, || {
        int_apo.process_raw(bytes_in.as_ptr(), bytes_out.as_mut_ptr(), 480, BUFFER_VALID);
    });
    assert_eq!(copies, 0, "integer pass-through");
    assert_eq!(int_apo.unlock(), S_OK);
}
