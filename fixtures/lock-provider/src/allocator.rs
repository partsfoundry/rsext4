use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

const HEAP_BYTES: usize = 128 * 1024 * 1024;

#[repr(align(4096))]
#[allow(dead_code)]
struct Heap([u8; HEAP_BYTES]);

static mut HEAP: Heap = Heap([0; HEAP_BYTES]);
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct BumpAllocator;

#[global_allocator]
static ALLOCATOR: BumpAllocator = BumpAllocator;

// SAFETY: `BumpAllocator::alloc` returns aligned regions of the static `HEAP` array and never
// reuses memory, and `dealloc` performs no work, so every allocation satisfies `GlobalAlloc`'s
// contract for the duration of the fixture program.
unsafe impl GlobalAlloc for BumpAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // `addr_of_mut!` forms a raw pointer to the static heap without creating a reference, and
        // only this allocator reads or advances the heap cursor.
        let base = ptr::addr_of_mut!(HEAP) as usize;
        let align = layout.align();
        let size = layout.size();
        let mut current = NEXT.load(Ordering::Relaxed);
        loop {
            let start = match base.checked_add(current) {
                Some(value) => value,
                None => return ptr::null_mut(),
            };
            let aligned = match start.checked_add(align - 1) {
                Some(value) => value & !(align - 1),
                None => return ptr::null_mut(),
            };
            let offset = match aligned.checked_sub(base) {
                Some(value) => value,
                None => return ptr::null_mut(),
            };
            let end = match offset.checked_add(size) {
                Some(value) => value,
                None => return ptr::null_mut(),
            };
            if end > HEAP_BYTES {
                return ptr::null_mut();
            }
            match NEXT.compare_exchange_weak(current, end, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return aligned as *mut u8,
                Err(observed) => current = observed,
            }
        }
    }

    unsafe fn dealloc(&self, _pointer: *mut u8, _layout: Layout) {}
}
