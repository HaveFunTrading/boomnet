//! The async resolver allocates nothing on the polling thread once running.

use boomnet::service::dns::{AsyncDnsResolver, DnsQuery, DnsResolver};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

struct Counting;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

fn count(alloc: bool) {
    let _ = COUNTING.try_with(|counting| {
        if counting.get() {
            COUNTS.with(|counts| {
                let (allocs, deallocs) = counts.get();
                counts.set(if alloc {
                    (allocs + 1, deallocs)
                } else {
                    (allocs, deallocs + 1)
                });
            });
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(true);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(false);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(true);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Start a lookup, poll it to its answer and drop it, counting this thread's allocations and
/// deallocations.
fn look_up(resolver: &AsyncDnsResolver, host: &str) -> (Option<SocketAddr>, (usize, usize)) {
    let deadline = Instant::now() + Duration::from_secs(10);
    COUNTS.with(|counts| counts.set((0, 0)));
    COUNTING.with(|counting| counting.set(true));
    let mut query = resolver.new_query(host, 443).unwrap();
    let first = loop {
        match query.poll() {
            Ok(addrs) => break addrs.into_iter().next(),
            Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => continue,
            Err(err) => panic!("{err}"),
        }
    };
    drop(query);
    COUNTING.with(|counting| counting.set(false));
    (first, COUNTS.with(Cell::get))
}

#[test]
fn async_lookups_allocate_nothing_on_the_polling_thread() {
    let resolver = AsyncDnsResolver::new().unwrap();
    for _ in 0..100 {
        let (addr, counts) = look_up(&resolver, "127.0.0.1");
        assert_eq!(Some("127.0.0.1:443".parse().unwrap()), addr);
        assert_eq!((0, 0), counts, "(allocations, deallocations) per lookup");
    }
}
