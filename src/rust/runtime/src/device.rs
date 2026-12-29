extern crate alloc;

use core::{
    alloc::{GlobalAlloc, Layout},
    ffi::c_void,
    panic::PanicInfo,
};

unsafe extern "C" {
    fn moonlightPlatformStart() -> bool;
    fn moonlightPlatformLog(message: *const u8, bytes: usize);
    fn moonlightPlatformLogLongestWriteUs() -> u64;
    fn moonlightPlatformFinish() -> bool;
    fn moonlightPlatformAbort() -> !;
    fn moonlightPlatformThreadProbe(probe: *mut ThreadProbe);
    fn moonlightAllocate(bytes: usize, alignment: usize) -> *mut c_void;
    fn moonlightFree(memory: *mut c_void);
}

struct Allocator;

unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { moonlightAllocate(layout.size(), layout.align()).cast() }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, _layout: Layout) {
        unsafe { moonlightFree(pointer.cast()) };
    }
}

#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    use core::fmt::Write;
    struct PanicText {
        text: [u8; 400],
        len: usize,
    }
    impl Write for PanicText {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let room = self.text.len() - self.len;
            let n = s.len().min(room);
            self.text[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }
    let mut out = PanicText {
        text: [0; 400],
        len: 0,
    };
    let _ = write!(out, "runtime: Rust panic: {info}");
    unsafe { moonlightPlatformLog(out.text.as_ptr(), out.len) };
    unsafe { moonlightPlatformAbort() }
}

pub(super) fn log(message: &str) {
    unsafe { moonlightPlatformLog(message.as_ptr(), message.len()) };
}

/// The longest write of queued log lines to the card since the last call.
pub(super) fn log_longest_write_us() -> u64 {
    unsafe { moonlightPlatformLogLongestWriteUs() }
}

#[repr(C)]
#[derive(Default)]
struct ThreadProbe {
    core_mask: u64,
    priority_mask: u64,
    main_core: i32,
    main_priority: i32,
    main_ideal_core: i32,
    log_core: i32,
    log_priority: i32,
    log_ideal_core: i32,
    main_affinity: u64,
    log_affinity: u64,
}

const _: () = assert!(size_of::<ThreadProbe>() == 56);

/// Whether a second core is open to the process, and where the main and log threads run.
fn log_threads() {
    let mut probe = ThreadProbe::default();
    unsafe { moonlightPlatformThreadProbe(&mut probe) };
    log(&alloc::format!(
        "threads: process cores={:#x} priorities={:#x} main core={} ideal={} affinity={:#x} priority={:#x} log core={} ideal={} affinity={:#x} priority={:#x}",
        probe.core_mask,
        probe.priority_mask,
        probe.main_core,
        probe.main_ideal_core,
        probe.main_affinity,
        probe.main_priority,
        probe.log_core,
        probe.log_ideal_core,
        probe.log_affinity,
        probe.log_priority
    ));
}

#[unsafe(export_name = "moonlightRustMain")]
pub extern "C" fn main() -> i32 {
    if !unsafe { moonlightPlatformStart() } {
        return 1;
    }
    log("Moonlight NX2 Rust frontend; native video behind verified capabilities");
    log("runtime: source revision follows");
    log(match option_env!("MOONLIGHT_REVISION") {
        Some(revision) => revision,
        None => "unknown",
    });
    log_threads();
    let passed = crate::native_frontend::run();
    log(if passed {
        "runtime: result PASS"
    } else {
        "runtime: result FAIL"
    });
    let retired = crate::sdk::process_retired();
    if retired {
        log("runtime: retained resources; exit process, restart before another GPU test");
    }
    let closed = unsafe { moonlightPlatformFinish() };
    if retired {
        unsafe { crate::sdk::svcExitProcess() }
    }
    i32::from(!passed || !closed)
}
