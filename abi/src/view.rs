//! the host side of the views generated code reaches memory through, see
//! Context::read_view: memory shared between mappings, which the guest's
//! physical memory lives in, a view of the guest's whole address space with
//! each page mapped from it or not and readable, writable or neither, and a
//! hook for the faults an access to a page it can't reach makes, which the
//! host handles and has the access try again.
//!
//! a view is 4 GiB and a little more, an access at the very top running
//! past the end, and pages are 4 KiB. this is the one place that knows how
//! each system does it: mmap and SIGSEGV where there is a unix, placeholders
//! and a vectored handler on Windows, which can map a view a page at a time
//! only from Windows 10, version 1803.
//!
//! the host can also let one access through a page it keeps closed, an
//! access beside what it watches there, where the system lets that be
//! done: on Windows on x86-64 by opening the page for one instruction, and
//! on Linux and Android on AArch64 by doing the load or store itself.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};

/// a guest page.
pub const PAGE_SIZE: usize = 0x1000;
/// the widest access generated code makes, a pair of 64-bit registers: an
/// access that faults at an address reaches no further than this from it.
pub const WIDEST_ACCESS: usize = 16;
/// the guest addresses a view covers, past the 32 bits for an access that
/// starts at the top and runs on, WIDEST_ACCESS at most.
pub const VIEW_SIZE: usize = (1 << 32) + PAGE_SIZE;

/// what an access may do on a page of a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    None,
    Read,
    ReadWrite,
}

/// memory that can be mapped at more than one place, the guest's physical
/// memory, mapped whole once for the host to use as it likes.
pub struct Shared {
    os: os::Shared,
    base: *mut u8,
    size: usize,
}

// SAFETY: the mapping is plain memory owned by this value, what is done
// with it is up to whoever holds it
unsafe impl Send for Shared {}

impl Shared {
    /// size bytes of zeros, a whole number of pages.
    pub fn new(size: usize) -> io::Result<Shared> {
        if size == 0 || !size.is_multiple_of(PAGE_SIZE) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("shared memory of {size} bytes, not a whole number of pages")));
        }
        let (os, base) = os::Shared::new(size)?;
        Ok(Shared { os, base, size })
    }

    /// where the whole of it is mapped for the host.
    pub fn as_ptr(&self) -> *mut u8 {
        self.base
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.os.unmap_host(self.base, self.size);
    }
}

/// a view of the guest's address space.
pub struct View {
    os: os::View,
    base: *mut u8,
}

// SAFETY: as for Shared
unsafe impl Send for View {}

/// whether this system can make views, or why not: a host that can't runs
/// the guest's code some other way, such as in an interpreter.
pub fn supported() -> io::Result<()> {
    os::supported()
}

impl View {
    /// a view with nothing mapped.
    pub fn new() -> io::Result<View> {
        let (os, base) = os::View::new()?;
        let view = View { os, base };
        register(base as usize);
        Ok(view)
    }

    /// where guest address 0 is.
    pub fn base(&self) -> *mut u8 {
        self.base
    }

    /// where a host address is in this view, when it is: the guest address,
    /// or for the page past the top, 2^32 and more.
    pub fn offset(&self, host: usize) -> Option<usize> {
        let offset = host.wrapping_sub(self.base as usize);
        (offset < VIEW_SIZE).then_some(offset)
    }

    /// maps len bytes of shared from from at offset at, with access, in
    /// place of whatever was there.
    pub fn map(&mut self, at: usize, shared: &Shared, from: usize, len: usize, access: Access) -> io::Result<()> {
        check(at, len)?;
        if !from.is_multiple_of(PAGE_SIZE) || from.checked_add(len).is_none_or(|end| end > shared.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("0x{len:X} bytes at 0x{from:X} of shared memory of 0x{:X}", shared.size)));
        }
        self.os.map(self.base, at, &shared.os, from, len, access)
    }

    /// leaves len bytes at offset at unmapped.
    pub fn unmap(&mut self, at: usize, len: usize) -> io::Result<()> {
        check(at, len)?;
        self.os.unmap(self.base, at, len)
    }

    /// what accesses may do on len bytes of mapped pages at offset at.
    pub fn protect(&mut self, at: usize, len: usize, access: Access) -> io::Result<()> {
        check(at, len)?;
        self.os.protect(self.base, at, len, access)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        unregister(self.base as usize);
        self.os.release(self.base);
    }
}

fn check(at: usize, len: usize) -> io::Result<()> {
    if !at.is_multiple_of(PAGE_SIZE) || !len.is_multiple_of(PAGE_SIZE) || at.checked_add(len).is_none_or(|end| end > VIEW_SIZE) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("0x{len:X} bytes at 0x{at:X}, not whole pages of a view")));
    }
    Ok(())
}

// -- faults --------------------------------------------------------------

/// what the host made of a fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// the access goes again, what it needed done.
    Again,
    /// the access goes through the page of a view at host address page
    /// this once, the page staying as it is for the next: the page the
    /// fault was at, or for an access running onto the next page, that
    /// one. alias is where the same page is open to the host, or null to
    /// discard a write to a read-only or unmapped page without modifying it.
    Once { page: usize, alias: *mut u8 },
    /// not the host's to handle.
    Not,
}

/// what handles a fault at a host address in a view, the access starting
/// there or just before. write says whether the faulting access is a store,
/// and once says whether the system can let this access through a page once,
/// see Fault::Once, which the handler gives only then.
pub type FaultHandler = fn(address: usize, write: bool, once: bool) -> Fault;

/// whether this system can let an access through a page once, for some
/// accesses at least: the plain loads and stores of AArch64, any on x86-64
/// Windows.
pub const ONCE: bool = cfg!(any(all(windows, target_arch = "x86_64"), all(target_arch = "aarch64", any(target_os = "linux", target_os = "android"))));

static HANDLER: AtomicUsize = AtomicUsize::new(0);

/// the views there are, for the system's handler to tell a fault in one
/// from any other without taking a lock.
const MOST_VIEWS: usize = 256;
static VIEWS: [AtomicUsize; MOST_VIEWS] = [const { AtomicUsize::new(0) }; MOST_VIEWS];

fn register(base: usize) {
    let slot = VIEWS.iter().find(|slot| slot.compare_exchange(0, base, Ordering::AcqRel, Ordering::Acquire).is_ok());
    // more views than slots only means faults in the extra ones go to the
    // handlers that were there before, which end the process
    if slot.is_none() {
        log_once("more views than the fault handler keeps");
    }
}

fn unregister(base: usize) {
    for slot in &VIEWS {
        let _ = slot.compare_exchange(base, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

fn in_a_view(address: usize) -> bool {
    VIEWS.iter().any(|slot| {
        let base = slot.load(Ordering::Acquire);
        base != 0 && address.wrapping_sub(base) < VIEW_SIZE
    })
}

fn log_once(what: &str) {
    static SAID: std::sync::Once = std::sync::Once::new();
    // log rather than stderr, which goes nowhere on Android
    SAID.call_once(|| log::error!("recomp-abi view: {what}"));
}

/// has handler take every fault in a view from now on, in whatever thread
/// makes it, while it runs there. one handler serves the process: setting
/// another replaces it. faults elsewhere go to the handlers there were.
pub fn on_fault(handler: FaultHandler) -> io::Result<()> {
    HANDLER.store(handler as usize, Ordering::Release);
    os::install()
}

/// the fault at a host address, which the system's handler hands over.
fn fault(address: usize, write: bool, once: bool) -> Fault {
    if !in_a_view(address) {
        return Fault::Not;
    }
    let handler = HANDLER.load(Ordering::Acquire);
    if handler == 0 {
        return Fault::Not;
    }
    // SAFETY: only FaultHandlers are stored there
    let handler: FaultHandler = unsafe { std::mem::transmute::<usize, FaultHandler>(handler) };
    // the guest's code may have the processor flushing, which the host's
    // is not to
    let _flushing = crate::fpcr::Flushing::host();
    match handler(address, write, once) {
        Fault::Once { .. } if !once => {
            log_once("the host let an access through once where it can't be");
            Fault::Not
        }
        handled => handled,
    }
}

/// the loads and stores of AArch64 that reach memory through one general
/// register, which a fault can be handled for by doing them.
#[cfg(any(test, all(target_arch = "aarch64", any(target_os = "linux", target_os = "android"))))]
mod a64 {
    /// one load or store: where, how many bytes, and what to do with them.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Transfer {
        pub address: u64,
        pub bytes: usize,
        pub load: Option<Load>,
        /// the data register, 31 being the zero register, or a vector
        /// register where vector says, which a load clears above its bytes.
        pub data: usize,
        pub vector: bool,
        /// the base register and the address it holds after, pre- and
        /// post-indexed forms only, 31 being the stack pointer.
        pub writeback: Option<(usize, u64)>,
    }

    /// what a load puts in its register.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Load {
        /// zero-extended.
        Zero,
        /// sign-extended to 32 bits, the top 32 zero.
        Signed32,
        /// sign-extended to 64 bits.
        Signed64,
    }

    /// the transfer an instruction makes, register(n) being register n's
    /// value with 31 the stack pointer, or none for any other instruction.
    pub fn decode(instruction: u32, register: impl Fn(usize) -> u64) -> Option<Transfer> {
        let field = |at: u32, width: u32| (instruction >> at) & ((1 << width) - 1);
        // size 111 V 0x opc: the load/store register group, V set for the
        // vector registers, which hold the guest's floats
        if field(27, 3) != 0b111 || field(25, 1) != 0 {
            return None;
        }
        let vector = field(26, 1) == 1;
        let size = field(30, 2);
        let load = match (field(22, 2), size) {
            // 16 bytes, no load or store of the guest's
            (0b10.., _) if vector => return None,
            (0b00, _) => None,
            (0b01, _) => Some(Load::Zero),
            (0b10, 0..=2) => Some(Load::Signed64),
            (0b11, 0..=1) => Some(Load::Signed32),
            // prefetches and the rest
            _ => return None,
        };
        let base_register = field(5, 5) as usize;
        let base = register(base_register);
        let (address, writeback) = if field(24, 1) == 1 {
            // unsigned offset, scaled
            (base.wrapping_add((field(10, 12) as u64) << size), None)
        } else if field(21, 1) == 0 {
            let offset = ((field(12, 9) as i32) << 23 >> 23) as i64 as u64;
            match field(10, 2) {
                0b00 => (base.wrapping_add(offset), None),
                0b01 => (base, Some((base_register, base.wrapping_add(offset)))),
                0b11 => (base.wrapping_add(offset), Some((base_register, base.wrapping_add(offset)))),
                // unprivileged
                _ => return None,
            }
        } else if field(10, 2) == 0b10 {
            // register offset, extended and shifted by the size or not
            let index = field(16, 5) as usize;
            let index = if index == 31 { 0 } else { register(index) };
            let extended = match field(13, 3) {
                0b010 => index as u32 as u64,
                0b011 | 0b111 => index,
                0b110 => index as u32 as i32 as i64 as u64,
                _ => return None,
            };
            (base.wrapping_add(extended << (field(12, 1) * size)), None)
        } else {
            // atomics
            return None;
        };
        Some(Transfer { address, bytes: 1 << size, load, data: field(0, 5) as usize, vector, writeback })
    }

    /// what a load of bytes leaves in its register.
    pub fn loaded(value: u64, bytes: usize, load: Load) -> u64 {
        let bits = bytes as u32 * 8;
        let signed = if bits == 64 { value } else { (((value << (64 - bits)) as i64) >> (64 - bits)) as u64 };
        match load {
            Load::Zero => value,
            Load::Signed32 => signed as u32 as u64,
            Load::Signed64 => signed,
        }
    }
}

#[cfg(unix)]
mod os {
    //! mmap: a memfd (or shm on other unixes) for shared memory, a
    //! reservation of no access for a view, and SIGSEGV and SIGBUS.

    use super::{Access, PAGE_SIZE, VIEW_SIZE};
    use std::io;

    pub struct Shared {
        fd: libc::c_int,
    }

    fn last() -> io::Error {
        io::Error::last_os_error()
    }

    fn prot(access: Access) -> libc::c_int {
        match access {
            Access::None => libc::PROT_NONE,
            Access::Read => libc::PROT_READ,
            Access::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn anonymous_fd() -> io::Result<libc::c_int> {
        // the syscall rather than libc's memfd_create, which older Android
        // releases don't have
        // SAFETY: a name that ends in a NUL, and flags the call takes
        let fd = unsafe { libc::syscall(libc::SYS_memfd_create, c"recomp-memory".as_ptr(), libc::MFD_CLOEXEC as libc::c_uint) };
        if fd < 0 {
            return Err(last());
        }
        Ok(fd as libc::c_int)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn anonymous_fd() -> io::Result<libc::c_int> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("/recomp-{}-{}\0", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        // SAFETY: a NUL-terminated name, unlinked as soon as it is open
        unsafe {
            let fd = libc::shm_open(name.as_ptr().cast(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600);
            if fd < 0 {
                return Err(last());
            }
            libc::shm_unlink(name.as_ptr().cast());
            Ok(fd)
        }
    }

    impl Shared {
        pub fn new(size: usize) -> io::Result<(Shared, *mut u8)> {
            let fd = anonymous_fd()?;
            // SAFETY: an fd of our own, a size, and a fresh mapping of it
            unsafe {
                if libc::ftruncate(fd, size as libc::off_t) != 0 {
                    let error = last();
                    libc::close(fd);
                    return Err(error);
                }
                let base = libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
                if base == libc::MAP_FAILED {
                    let error = last();
                    libc::close(fd);
                    return Err(error);
                }
                Ok((Shared { fd }, base.cast()))
            }
        }

        pub fn unmap_host(&self, base: *mut u8, size: usize) {
            // SAFETY: the mapping new made, and the fd it owns
            unsafe {
                libc::munmap(base.cast(), size);
                libc::close(self.fd);
            }
        }
    }

    pub struct View;

    /// address space that maps nothing and can't be reached.
    // SAFETY (callers): at is inside a view's reservation, which only it uses
    unsafe fn reserve(at: *mut u8, len: usize) -> io::Result<()> {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED;
        // SAFETY: as the caller says
        if unsafe { libc::mmap(at.cast(), len, libc::PROT_NONE, flags, -1, 0) } == libc::MAP_FAILED {
            return Err(last());
        }
        Ok(())
    }

    /// a system of bigger pages, such as Android's of 16 KiB, can't map or
    /// protect a guest page alone.
    pub fn supported() -> io::Result<()> {
        // SAFETY: a query with no arguments
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if host_page != PAGE_SIZE as libc::c_long {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!("the system's pages are {host_page} bytes, a view needs pages of {PAGE_SIZE}")));
        }
        Ok(())
    }

    impl View {
        pub fn new() -> io::Result<(View, *mut u8)> {
            supported()?;
            let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
            // SAFETY: a reservation of address space only
            let base = unsafe { libc::mmap(std::ptr::null_mut(), VIEW_SIZE, libc::PROT_NONE, flags, -1, 0) };
            if base == libc::MAP_FAILED {
                return Err(last());
            }
            Ok((View, base.cast()))
        }

        pub fn map(&mut self, base: *mut u8, at: usize, shared: &Shared, offset: usize, len: usize, access: Access) -> io::Result<()> {
            // SAFETY: inside the reservation, which only this view uses
            let mapped = unsafe { libc::mmap(base.add(at).cast(), len, prot(access), libc::MAP_SHARED | libc::MAP_FIXED, shared.fd, offset as libc::off_t) };
            if mapped == libc::MAP_FAILED {
                return Err(last());
            }
            Ok(())
        }

        pub fn unmap(&mut self, base: *mut u8, at: usize, len: usize) -> io::Result<()> {
            // SAFETY: as in map
            unsafe { reserve(base.add(at), len) }
        }

        pub fn protect(&mut self, base: *mut u8, at: usize, len: usize, access: Access) -> io::Result<()> {
            // SAFETY: as in map, pages mapped there
            if unsafe { libc::mprotect(base.add(at).cast(), len, prot(access)) } != 0 {
                return Err(last());
            }
            Ok(())
        }

        pub fn release(&mut self, base: *mut u8) {
            // SAFETY: the reservation new made
            unsafe { libc::munmap(base.cast(), VIEW_SIZE) };
        }
    }

    static mut PREVIOUS_SEGV: Option<libc::sigaction> = None;
    static mut PREVIOUS_BUS: Option<libc::sigaction> = None;

    /// what handling a fault can call into: the host's GPU sync, and in it
    /// a driver that reserves tens of KiB of stack for a single call. The
    /// faulting thread's own stack can't be counted on for that: on
    /// Android it overflowed in the Adreno driver's vkCmdFillBuffer.
    const HANDLER_STACK_BYTES: usize = 8 << 20;

    /// gives the calling thread a stack for the handler, once. The system
    /// keeps using it for the thread's signals, so it is never unmapped.
    fn handler_stack() -> io::Result<()> {
        thread_local! {
            static READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        if READY.get() {
            return Ok(());
        }
        // SAFETY: an anonymous mapping of its own, handed to sigaltstack
        unsafe {
            let base = libc::mmap(
                std::ptr::null_mut(),
                HANDLER_STACK_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            );
            if base == libc::MAP_FAILED {
                return Err(last());
            }
            let stack = libc::stack_t { ss_sp: base, ss_flags: 0, ss_size: HANDLER_STACK_BYTES };
            if libc::sigaltstack(&stack, std::ptr::null_mut()) != 0 {
                let error = last();
                libc::munmap(base, HANDLER_STACK_BYTES);
                return Err(error);
            }
        }
        READY.set(true);
        Ok(())
    }

    pub fn install() -> io::Result<()> {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let mut result = Ok(());
        ONCE.call_once(|| {
            // SAFETY: handlers installed once, the old ones kept for faults
            // that aren't ours. SA_ONSTACK: they run on handler_stack
            unsafe {
                for (signal, previous) in [(libc::SIGSEGV, &raw mut PREVIOUS_SEGV), (libc::SIGBUS, &raw mut PREVIOUS_BUS)] {
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = on_signal as *const () as usize;
                    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                    libc::sigemptyset(&mut action.sa_mask);
                    let mut old: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(signal, &action, &mut old) != 0 {
                        result = Err(last());
                        return;
                    }
                    *previous = Some(old);
                }
            }
        });
        result?;
        // every thread that runs recompiled code asks again, the stack
        // being per thread
        handler_stack()
    }

    extern "C" fn on_signal(signal: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
        // SAFETY: the kernel hands a valid siginfo for these signals
        let address = unsafe { (*info).si_addr() } as usize;
        // SAFETY: the kernel hands the context of the thread that faulted
        if unsafe { handled(address, context) } {
            return;
        }
        // not ours: the handler there was decides, or the default ends it
        // SAFETY: read after install wrote it, and handlers of the kinds
        // sigaction stores
        unsafe {
            let previous = if signal == libc::SIGBUS { (&raw const PREVIOUS_BUS).read() } else { (&raw const PREVIOUS_SEGV).read() };
            match previous {
                Some(old) if old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > libc::SIG_IGN => {
                    let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = std::mem::transmute(old.sa_sigaction);
                    handler(signal, info, context);
                }
                Some(old) if old.sa_sigaction > libc::SIG_IGN => {
                    let handler: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
                    handler(signal);
                }
                _ => {
                    // the default: the access comes again and ends the process
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = libc::SIG_DFL;
                    libc::sigaction(signal, &action, std::ptr::null_mut());
                }
            }
        }
    }

    /// the kernel's ucontext on AArch64 (arch/arm64/include/uapi/asm/
    /// ucontext.h), not libc's, which on Android left out the padding after
    /// the signal mask in some releases and put the registers in the wrong
    /// place: the mask is padded to 128 bytes, and the registers follow at
    /// 16 bytes' alignment.
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    #[repr(C)]
    struct KernelContext {
        flags: u64,
        link: *mut libc::c_void,
        stack: libc::stack_t,
        signal_mask: [u8; 128],
        machine: KernelMachine,
    }

    /// the kernel's sigcontext on AArch64 (arch/arm64/include/uapi/asm/
    /// sigcontext.h), including the __reserved extension area where the
    /// kernel places esr_context for data aborts.
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    #[repr(C, align(16))]
    struct KernelMachine {
        fault_address: u64,
        regs: [u64; 31],
        sp: u64,
        pc: u64,
        pstate: u64,
        _pad: u64,
        reserved: [u8; 4096],
    }

    // where the kernel puts them: 8 + 8 + 24 + 128, rounded up to 16
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    const _: () = {
        assert!(std::mem::offset_of!(KernelContext, machine) == 176);
        assert!(std::mem::offset_of!(KernelMachine, pc) == 264);
        assert!(std::mem::offset_of!(KernelMachine, reserved) == 288);
    };

    /// where the contents of the kernel's record of a kind start in
    /// sigcontext.__reserved, after its magic number and size, if it is
    /// there and holds len bytes of them.
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    fn record(reserved: &[u8; 4096], kind: u32, len: usize) -> Option<usize> {
        const HEAD: usize = 8;
        let word = |at: usize| u32::from_ne_bytes(reserved[at..at + 4].try_into().expect("4 bytes"));
        let mut offset = 0usize;
        while offset + HEAD <= reserved.len() {
            let (magic, size) = (word(offset), word(offset + 4) as usize);
            if size < HEAD || offset + size > reserved.len() {
                return None;
            }
            if magic == kind {
                return (size >= HEAD + len).then_some(offset + HEAD);
            }
            offset += size;
        }
        None
    }

    /// whether a data abort was a write, by WnR in ESR_EL1, from the
    /// kernel's esr_context.
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    fn esr_is_write(reserved: &[u8; 4096]) -> Option<bool> {
        const ESR_MAGIC: u32 = 0x4553_5201;
        const WRITE_NOT_READ: u64 = 1 << 6;
        let at = record(reserved, ESR_MAGIC, 8)?;
        Some(u64::from_ne_bytes(reserved[at..at + 8].try_into().ok()?) & WRITE_NOT_READ != 0)
    }

    /// where the 32 vector registers are, 16 bytes each, in the kernel's
    /// fpsimd_context, after fpsr and fpcr.
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    fn vector_registers(reserved: &[u8; 4096]) -> Option<usize> {
        const FPSIMD_MAGIC: u32 = 0x4650_8001;
        record(reserved, FPSIMD_MAGIC, 8 + 32 * 16).map(|at| at + 8)
    }

    /// bytes of memory, any alignment, zero-extended.
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    unsafe fn read(at: *const u8, bytes: usize) -> u64 {
        let mut value = [0; 8];
        // SAFETY: as the caller says, that many readable bytes
        unsafe { std::ptr::copy_nonoverlapping(at, value.as_mut_ptr(), bytes) };
        u64::from_le_bytes(value)
    }

    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    unsafe fn write_bytes(at: *mut u8, bytes: usize, value: u64) {
        // SAFETY: as the caller says, that many writable bytes
        unsafe { std::ptr::copy_nonoverlapping(value.to_le_bytes().as_ptr(), at, bytes) };
    }

    /// whether the host handled a fault at address, with the thread's
    /// context, doing the load or store itself where it let it through once.
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    unsafe fn handled(address: usize, context: *mut libc::c_void) -> bool {
        use super::a64;
        // a crash anywhere else goes on to the handlers there were as it
        // is, before anything here reads what the thread was running
        if !super::in_a_view(address) {
            return false;
        }
        // SAFETY: as the caller says, the kernel's ucontext
        let machine = unsafe { &mut (*context.cast::<KernelContext>()).machine };
        let register = |n: usize| if n == 31 { machine.sp } else { machine.regs[n] };
        let vectors = vector_registers(&machine.reserved);
        // SAFETY: the instruction that faulted, in code that runs
        let instruction = unsafe { (machine.pc as *const u32).read() };
        // once only for an access inside the page that faulted, which is
        // where it starts then
        let page = address & !(PAGE_SIZE - 1);
        let transfer = a64::decode(instruction, register)
            .filter(|t| !t.vector || vectors.is_some())
            .filter(|t| t.address as usize & !(PAGE_SIZE - 1) == page && (t.address as usize + t.bytes - 1) & !(PAGE_SIZE - 1) == page);
        let at = transfer.map_or(address, |t| t.address as usize);
        let write = esr_is_write(&machine.reserved).unwrap_or_else(|| transfer.map_or(true, |t| t.load.is_none()));
        match super::fault(at, write, transfer.is_some()) {
            super::Fault::Again => true,
            super::Fault::Not => false,
            super::Fault::Once { alias, .. } => {
                let t = transfer.expect("a transfer to let through once");
                // SAFETY: the host says alias holds the page open, and the
                // transfer lies inside it
                let host = (!alias.is_null()).then(|| unsafe { alias.add(t.address as usize & (PAGE_SIZE - 1)) });
                match (t.load, host) {
                    (Some(load), host) => {
                        // SAFETY: as above
                        let value = a64::loaded(host.map_or(0, |host| unsafe { read(host, t.bytes) }), t.bytes, load);
                        if t.vector {
                            let at = vectors.expect("vector registers") + t.data * 16;
                            machine.reserved[at..at + 16].copy_from_slice(&u128::from(value).to_ne_bytes());
                        } else if t.data != 31 {
                            machine.regs[t.data] = value;
                        }
                    }
                    (None, Some(host)) => {
                        let value = if t.vector {
                            let at = vectors.expect("vector registers") + t.data * 16;
                            u64::from_ne_bytes(machine.reserved[at..at + 8].try_into().expect("8 bytes"))
                        } else if t.data == 31 {
                            0
                        } else {
                            machine.regs[t.data]
                        };
                        // SAFETY: as above
                        unsafe { write_bytes(host, t.bytes, value) };
                    }
                    (None, None) => {}
                }
                if let Some((base, value)) = t.writeback {
                    if base == 31 {
                        machine.sp = value;
                    } else {
                        machine.regs[base] = value;
                    }
                }
                machine.pc += 4;
                true
            }
        }
    }

    /// whether the host handled a fault at address, an access it can't let
    /// through once here.
    #[cfg(not(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android"))))]
    unsafe fn handled(address: usize, context: *mut libc::c_void) -> bool {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let write = unsafe { ((*context.cast::<libc::ucontext_t>()).uc_mcontext.gregs[libc::REG_ERR as usize] & 2) != 0 };
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let write = {
            let _ = context;
            true
        };
        super::fault(address, write, false) == super::Fault::Again
    }

}

#[cfg(windows)]
mod os {
    //! a pagefile-backed section for shared memory, and a view as
    //! placeholders: what isn't mapped is a placeholder, split off where a
    //! mapping goes and joined again when it goes, since a view of a section
    //! replaces exactly one placeholder and can only be unmapped whole.

    use super::{Access, PAGE_SIZE, VIEW_SIZE};
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, EXCEPTION_ACCESS_VIOLATION, EXCEPTION_SINGLE_STEP, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, MapViewOfFile3, UnmapViewOfFile, UnmapViewOfFile2, VirtualAlloc2, VirtualFree, VirtualProtect, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MEM_PRESERVE_PLACEHOLDER,
        MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    const PAGES: usize = VIEW_SIZE / PAGE_SIZE;

    /// VirtualFree's flags for placeholders, which windows-sys names for
    /// UnmapViewOfFile2 only.
    const FREE_PRESERVE_PLACEHOLDER: u32 = 0x2;
    const FREE_COALESCE_PLACEHOLDERS: u32 = 0x1;

    fn last() -> io::Error {
        io::Error::last_os_error()
    }

    fn protection(access: Access) -> u32 {
        match access {
            Access::None => PAGE_NOACCESS,
            Access::Read => PAGE_READONLY,
            Access::ReadWrite => PAGE_READWRITE,
        }
    }

    pub struct Shared {
        section: HANDLE,
    }

    impl Shared {
        pub fn new(size: usize) -> io::Result<(Shared, *mut u8)> {
            let size = size as u64;
            // SAFETY: a new pagefile-backed section and a mapping of it
            unsafe {
                let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, (size >> 32) as u32, size as u32, std::ptr::null());
                if section.is_null() {
                    return Err(last());
                }
                let base = MapViewOfFile(section, FILE_MAP_ALL_ACCESS, 0, 0, 0);
                if base.Value.is_null() {
                    let error = last();
                    CloseHandle(section);
                    return Err(error);
                }
                Ok((Shared { section }, base.Value.cast()))
            }
        }

        pub fn unmap_host(&self, base: *mut u8, _size: usize) {
            // SAFETY: the mapping and the section new made
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: base.cast() });
                CloseHandle(self.section);
            }
        }
    }

    /// a mapping in a view: its length, the section and where in it, and
    /// nothing else, its pages' protection being in View::access.
    struct Mapped {
        len: usize,
        section: HANDLE,
        offset: usize,
    }

    pub struct View {
        /// the placeholders, start to end.
        free: BTreeMap<usize, usize>,
        /// the mappings, by start.
        mapped: BTreeMap<usize, Mapped>,
        /// each page's protection, for a mapping put back in pieces.
        access: Vec<Access>,
    }

    /// Windows pages are always 4 KiB.
    pub fn supported() -> io::Result<()> {
        Ok(())
    }

    impl View {
        pub fn new() -> io::Result<(View, *mut u8)> {
            // SAFETY: a reservation of address space as one placeholder
            let base = unsafe { VirtualAlloc2(GetCurrentProcess(), std::ptr::null(), VIEW_SIZE, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, std::ptr::null_mut(), 0) };
            if base.is_null() {
                return Err(last());
            }
            let view = View { free: BTreeMap::from([(0, VIEW_SIZE)]), mapped: BTreeMap::new(), access: vec![Access::None; PAGES] };
            Ok((view, base.cast()))
        }

        /// makes [at, at + len) a placeholder of its own, out of the one
        /// holding it.
        fn split(&mut self, base: *mut u8, at: usize, len: usize) -> io::Result<()> {
            let (&start, &end) = self.free.range(..=at).next_back().filter(|&(_, &end)| end >= at + len).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("0x{len:X} bytes at 0x{at:X} of a view are not all unmapped"))
            })?;
            if start == at && end == at + len {
                return Ok(());
            }
            // SAFETY: a range of a placeholder of this view's reservation
            if unsafe { VirtualFree(base.add(at).cast(), len, MEM_RELEASE | FREE_PRESERVE_PLACEHOLDER) } == 0 {
                return Err(last());
            }
            self.free.remove(&start);
            if start < at {
                self.free.insert(start, at);
            }
            self.free.insert(at, at + len);
            if at + len < end {
                self.free.insert(at + len, end);
            }
            Ok(())
        }

        /// joins [at, at + len), a placeholder now, with those beside it.
        fn join(&mut self, base: *mut u8, at: usize, len: usize) {
            let mut start = at;
            let mut end = at + len;
            if let Some((&before, &before_end)) = self.free.range(..at).next_back() {
                if before_end == at {
                    start = before;
                }
            }
            if let Some(&after_end) = self.free.get(&end) {
                end = after_end;
            }
            self.free.insert(at, at + len);
            if (start, end) == (at, at + len) {
                return;
            }
            // SAFETY: placeholders next to each other in this view's reservation
            if unsafe { VirtualFree(base.add(start).cast(), end - start, MEM_RELEASE | FREE_COALESCE_PLACEHOLDERS) } == 0 {
                // apart they still work, a mapping across them only can't
                // go in, which split then says
                return;
            }
            let joined: Vec<usize> = self.free.range(start..end).map(|(&from, _)| from).collect();
            for from in joined {
                self.free.remove(&from);
            }
            self.free.insert(start, end);
        }

        /// a view of section from offset in the placeholder [at, at + len).
        fn put(&mut self, base: *mut u8, at: usize, section: HANDLE, offset: usize, len: usize) -> io::Result<()> {
            self.split(base, at, len)?;
            // SAFETY: a placeholder of exactly this range, and a section
            let view = unsafe {
                MapViewOfFile3(section, GetCurrentProcess(), base.add(at).cast(), offset as u64, len, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0)
            };
            if view.Value.is_null() {
                return Err(last());
            }
            self.free.remove(&at);
            self.mapped.insert(at, Mapped { len, section, offset });
            Ok(())
        }

        /// protections as access has them over [at, at + len).
        fn apply(&mut self, base: *mut u8, at: usize, len: usize) -> io::Result<()> {
            let mut page = at / PAGE_SIZE;
            let end = (at + len) / PAGE_SIZE;
            while page < end {
                let access = self.access[page];
                let run = self.access[page..end].iter().take_while(|&&a| a == access).count();
                let mut old = 0;
                // SAFETY: mapped pages of this view
                if unsafe { VirtualProtect(base.add(page * PAGE_SIZE).cast::<c_void>(), run * PAGE_SIZE, protection(access), &mut old) } == 0 {
                    return Err(last());
                }
                page += run;
            }
            Ok(())
        }

        pub fn map(&mut self, base: *mut u8, at: usize, shared: &Shared, offset: usize, len: usize, access: Access) -> io::Result<()> {
            self.unmap(base, at, len)?;
            self.put(base, at, shared.section, offset, len)?;
            self.access[at / PAGE_SIZE..(at + len) / PAGE_SIZE].fill(access);
            self.apply(base, at, len)
        }

        pub fn unmap(&mut self, base: *mut u8, at: usize, len: usize) -> io::Result<()> {
            let end = at + len;
            let hit: Vec<usize> = self.mapped.range(..end).filter(|(&start, m)| start + m.len > at).map(|(&start, _)| start).collect();
            for start in hit {
                let Mapped { len: whole, section, offset } = self.mapped.remove(&start).expect("a mapping just found");
                // SAFETY: a view this one mapped there
                if unsafe { UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: base.add(start).cast() }, MEM_PRESERVE_PLACEHOLDER) } == 0 {
                    return Err(last());
                }
                self.free.insert(start, start + whole);
                // the pieces of it outside the range go back as they were
                if start < at {
                    self.put(base, start, section, offset, at - start)?;
                    self.apply(base, start, at - start)?;
                }
                if start + whole > end {
                    self.put(base, end, section, offset + (end - start), start + whole - end)?;
                    self.apply(base, end, start + whole - end)?;
                }
                let (from, to) = (start.max(at), (start + whole).min(end));
                self.access[from / PAGE_SIZE..to / PAGE_SIZE].fill(Access::None);
                self.free.remove(&from);
                self.join(base, from, to - from);
            }
            Ok(())
        }

        pub fn protect(&mut self, base: *mut u8, at: usize, len: usize, access: Access) -> io::Result<()> {
            self.access[at / PAGE_SIZE..(at + len) / PAGE_SIZE].fill(access);
            // VirtualProtect takes the pages of one view at a time
            let end = at + len;
            let hit: Vec<(usize, usize)> =
                self.mapped.range(..end).filter(|(&start, m)| start + m.len > at).map(|(&start, m)| (start.max(at), (start + m.len).min(end))).collect();
            for (from, to) in hit {
                self.apply(base, from, to - from)?;
            }
            Ok(())
        }

        pub fn release(&mut self, base: *mut u8) {
            // SAFETY: the views and placeholders new and map made
            unsafe {
                for &start in self.mapped.keys() {
                    UnmapViewOfFile2(GetCurrentProcess(), MEMORY_MAPPED_VIEW_ADDRESS { Value: base.add(start).cast() }, MEM_PRESERVE_PLACEHOLDER);
                }
                for &start in self.free.keys() {
                    VirtualFree(base.add(start).cast(), 0, MEM_RELEASE);
                }
            }
        }
    }

    pub fn install() -> io::Result<()> {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let mut result = Ok(());
        ONCE.call_once(|| {
            // SAFETY: a handler of the right signature, first in line
            if unsafe { AddVectoredExceptionHandler(1, Some(on_exception)) }.is_null() {
                result = Err(last());
            }
        });
        result
    }

    /// x86-64's trap flag, which has the processor stop after one
    /// instruction.
    #[cfg(target_arch = "x86_64")]
    const TRAP_FLAG: u32 = 0x100;

    struct SteppedPage {
        page: usize,
        protection: u32,
        /// when discarding a write (alias == null), the bytes before the
        /// stepped instruction ran, restored immediately after.
        restore: Option<(usize, usize, [u8; super::WIDEST_ACCESS])>,
    }

    std::thread_local! {
        /// the pages opened for the instruction being stepped through, with
        /// the protection each goes back to.
        static STEPPING: std::cell::RefCell<Vec<SteppedPage>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn on_exception(pointers: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows hands a valid record and context
        let (record, context) = unsafe { (&*(*pointers).ExceptionRecord, &mut *(*pointers).ContextRecord) };
        if record.ExceptionCode == EXCEPTION_SINGLE_STEP {
            return stepped(context);
        }
        if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || record.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let fault_addr = record.ExceptionInformation[1];
        let write = record.ExceptionInformation[0] != 0;
        match super::fault(fault_addr, write, super::ONCE) {
            super::Fault::Again => EXCEPTION_CONTINUE_EXECUTION,
            super::Fault::Not => EXCEPTION_CONTINUE_SEARCH,
            super::Fault::Once { page, alias } => step_through(page, fault_addr, alias.is_null(), context),
        }
    }

    /// opens a page for the one instruction that faulted on it, which the
    /// processor stops after.
    #[cfg(target_arch = "x86_64")]
    fn step_through(
        page: usize,
        fault_addr: usize,
        discard: bool,
        context: &mut windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    ) -> i32 {
        let mut old = 0;
        // SAFETY: a mapped page of a view, the host says
        if unsafe { VirtualProtect(page as *mut c_void, PAGE_SIZE, PAGE_READWRITE, &mut old) } == 0 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let restore = if discard {
            let start = if fault_addr >= page && fault_addr < page + PAGE_SIZE { fault_addr } else { page };
            let len = super::WIDEST_ACCESS.min(page + PAGE_SIZE - start);
            let mut saved = [0u8; super::WIDEST_ACCESS];
            // SAFETY: page was just opened PAGE_READWRITE and [start, start + len) lies inside it
            unsafe { std::ptr::copy_nonoverlapping(start as *const u8, saved.as_mut_ptr(), len) };
            Some((start, len, saved))
        } else {
            None
        };
        STEPPING.with_borrow_mut(|stepping| stepping.push(SteppedPage { page, protection: old, restore }));
        context.EFlags |= TRAP_FLAG;
        EXCEPTION_CONTINUE_EXECUTION
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn step_through(
        _page: usize,
        _fault_addr: usize,
        _discard: bool,
        _context: &mut windows_sys::Win32::System::Diagnostics::Debug::CONTEXT,
    ) -> i32 {
        EXCEPTION_CONTINUE_SEARCH
    }

    /// the instruction stepped through is done: its pages close again.
    /// a step of anyone else's goes on to them.
    fn stepped(_context: &mut windows_sys::Win32::System::Diagnostics::Debug::CONTEXT) -> i32 {
        let pages = STEPPING.with_borrow_mut(std::mem::take);
        if pages.is_empty() {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        for entry in pages {
            if let Some((start, len, saved)) = entry.restore {
                // SAFETY: page is still PAGE_READWRITE until VirtualProtect below
                unsafe { std::ptr::copy_nonoverlapping(saved.as_ptr(), start as *mut u8, len) };
            }
            let mut old = 0;
            // SAFETY: the page step_through opened
            unsafe { VirtualProtect(entry.page as *mut c_void, PAGE_SIZE, entry.protection, &mut old) };
        }
        #[cfg(target_arch = "x86_64")]
        {
            _context.EFlags &= !TRAP_FLAG;
        }
        EXCEPTION_CONTINUE_EXECUTION
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a page mapped twice holds the same bytes at both, and unmapping part
    /// of a mapping leaves the rest. volatile, as the compiler takes the
    /// addresses for different memory and reorders what isn't.
    #[test]
    fn pages_mapped_twice_share_their_bytes() {
        let shared = Shared::new(16 * PAGE_SIZE).unwrap();
        let mut view = View::new().unwrap();
        view.map(0x1000_0000, &shared, 0, 8 * PAGE_SIZE, Access::ReadWrite).unwrap();
        view.map(0x2000_0000, &shared, 0, 8 * PAGE_SIZE, Access::Read).unwrap();
        // SAFETY: pages just mapped
        unsafe {
            view.base().add(0x1000_0004).write_volatile(7);
            assert_eq!(view.base().add(0x2000_0004).read_volatile(), 7);
            assert_eq!(shared.as_ptr().add(4).read_volatile(), 7);
        }
        view.unmap(0x1000_2000, 2 * PAGE_SIZE).unwrap();
        // SAFETY: pages still mapped, either side of those unmapped
        unsafe {
            view.base().add(0x1000_1000).write_volatile(1);
            view.base().add(0x1000_4000).write_volatile(4);
            assert_eq!(shared.as_ptr().add(0x1000).read_volatile(), 1);
            assert_eq!(shared.as_ptr().add(0x4000).read_volatile(), 4);
        }
        // and the hole takes a mapping a page at a time
        view.map(0x1000_3000, &shared, 15 * PAGE_SIZE, PAGE_SIZE, Access::ReadWrite).unwrap();
        // SAFETY: as above
        unsafe {
            view.base().add(0x1000_3000).write_volatile(9);
            assert_eq!(*shared.as_ptr().add(15 * PAGE_SIZE), 9);
        }
    }

    /// maps, unmaps and protects pages at random over a stretch of a view,
    /// pieces of mappings among them, and checks after each step that every
    /// page reads the memory the steps say it maps, where it can be read.
    #[test]
    fn a_view_maps_what_it_was_told() {
        const PAGES: usize = 48;
        const AT: usize = 0x2000_0000;
        let shared = Shared::new(PAGES * PAGE_SIZE).unwrap();
        // each page of the shared memory holds its number
        for page in 0..PAGES {
            // SAFETY: a page of the memory just made
            unsafe { *shared.as_ptr().add(page * PAGE_SIZE) = page as u8 };
        }
        let mut view = View::new().unwrap();
        // what each page of the stretch maps and lets through
        let mut model: Vec<Option<(usize, Access)>> = vec![None; PAGES];
        let mut random = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random % below as u64) as usize
        };
        for step in 0..2000 {
            let first = next(PAGES);
            let len = 1 + next((PAGES - first).min(8));
            let access = [Access::None, Access::Read, Access::ReadWrite][next(3)];
            match next(3) {
                0 => {
                    let from = next(PAGES - len + 1);
                    view.map(AT + first * PAGE_SIZE, &shared, from * PAGE_SIZE, len * PAGE_SIZE, access).unwrap();
                    for i in 0..len {
                        model[first + i] = Some((from + i, access));
                    }
                }
                1 => {
                    view.unmap(AT + first * PAGE_SIZE, len * PAGE_SIZE).unwrap();
                    model[first..first + len].fill(None);
                }
                _ => {
                    // only pages mapped can be protected
                    let len = model[first..first + len].iter().take_while(|page| page.is_some()).count();
                    if len == 0 {
                        continue;
                    }
                    view.protect(AT + first * PAGE_SIZE, len * PAGE_SIZE, access).unwrap();
                    for page in &mut model[first..first + len] {
                        page.as_mut().unwrap().1 = access;
                    }
                }
            }
            for (page, mapped) in model.iter().enumerate() {
                #[cfg(windows)]
                {
                    use windows_sys::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE};
                    // SAFETY: a query of an address of the view
                    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                    unsafe { VirtualQuery(view.base().add(AT + page * PAGE_SIZE).cast(), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
                    let want = match mapped {
                        Some((_, Access::None)) => Some(PAGE_NOACCESS),
                        Some((_, Access::Read)) => Some(PAGE_READONLY),
                        Some((_, Access::ReadWrite)) => Some(PAGE_READWRITE),
                        None => None,
                    };
                    if let Some(want) = want {
                        assert_eq!(info.Protect, want, "step {step}: protection of page {page}");
                    }
                }
                if let Some((from, Access::Read | Access::ReadWrite)) = mapped {
                    // SAFETY: a page the model says is mapped and readable
                    let got = unsafe { std::ptr::read_volatile(view.base().add(AT + page * PAGE_SIZE)) };
                    assert_eq!(got as usize, *from, "step {step}: page {page}");
                }
            }
        }
    }

    static FAULTED: AtomicUsize = AtomicUsize::new(0);
    static FAULTS: AtomicUsize = AtomicUsize::new(0);
    static LAST_WRITE: AtomicUsize = AtomicUsize::new(2);
    static VIEW: std::sync::Mutex<Option<View>> = std::sync::Mutex::new(None);
    /// where the page the handler lets through once is open, 0 for none.
    static ALIAS: AtomicUsize = AtomicUsize::new(0);
    /// ALIAS where the handler has the access done nowhere, a write dropped.
    const DROPPED: usize = 1;

    /// opens the page that faulted, as a host would after handling it, or
    /// lets the access through once where ALIAS says and it can.
    fn open(address: usize, write: bool, once: bool) -> Fault {
        let mut view = VIEW.lock().unwrap();
        let view = view.as_mut().unwrap();
        let Some(at) = view.offset(address) else { return Fault::Not };
        FAULTED.store(at, Ordering::SeqCst);
        LAST_WRITE.store(write as usize, Ordering::SeqCst);
        FAULTS.fetch_add(1, Ordering::SeqCst);
        let alias = ALIAS.load(Ordering::SeqCst);
        if alias != 0 && once {
            let alias = if alias == DROPPED { 0 } else { alias };
            return Fault::Once { page: address & !(PAGE_SIZE - 1), alias: alias as *mut u8 };
        }
        match view.protect(at & !(PAGE_SIZE - 1), PAGE_SIZE, Access::ReadWrite) {
            Ok(()) => Fault::Again,
            Err(_) => Fault::Not,
        }
    }

    /// loads and stores of vector registers the handler does itself, as
    /// floats use: closed is the page, held its memory.
    #[cfg(target_arch = "aarch64")]
    unsafe fn vector_registers_go_through_once(closed: *mut u8, held: *mut u8) {
        use std::arch::asm;
        let faults = FAULTS.load(Ordering::SeqCst);
        let (at, held) = (closed.wrapping_add(0x40), held.wrapping_add(0x40).cast::<u64>());
        // the guest's flushing is back after the handler, which runs without
        let _flushing = crate::fpcr::Flushing::guest(crate::fpcr::FZ);
        // SAFETY: as the caller says, all within the page
        unsafe {
            held.write(u64::MAX);
            asm!("str s5, [{at}]", at = in(reg) at, in("v5") 0x1122_3344_5566_7788_u64);
            assert_eq!(held.read(), 0xFFFF_FFFF_5566_7788, "4 bytes and no more");
            asm!("str d5, [{at}]", at = in(reg) at, in("v5") 0x1122_3344_5566_7788_u64);
            assert_eq!(held.read(), 0x1122_3344_5566_7788);

            // a load clears the rest of its register and leaves the others
            let (mut low, mut high): (u64, u64);
            let (before, after): (u64, u64);
            asm!(
                "movi v4.16b, #0xAA", "movi v5.16b, #0xFF", "movi v6.16b, #0xBB",
                "ldr s5, [{at}]",
                "mov {low}, v5.d[0]", "mov {high}, v5.d[1]", "mov {before}, v4.d[1]", "mov {after}, v6.d[0]",
                at = in(reg) at, low = out(reg) low, high = out(reg) high, before = out(reg) before, after = out(reg) after,
                out("v4") _, out("v5") _, out("v6") _,
            );
            assert_eq!((low, high), (0x5566_7788, 0));
            assert_eq!((before, after), (0xAAAA_AAAA_AAAA_AAAA, 0xBBBB_BBBB_BBBB_BBBB));
            let mut next = at;
            asm!(
                "movi v5.16b, #0xFF", "ldr d5, [{next}], #8", "mov {low}, v5.d[0]", "mov {high}, v5.d[1]",
                next = inout(reg) next, low = out(reg) low, high = out(reg) high, out("v5") _,
            );
            assert_eq!((low, high, next), (0x1122_3344_5566_7788, 0, at.wrapping_add(8)));

            let alias = ALIAS.swap(DROPPED, Ordering::SeqCst);
            asm!("str s5, [{at}]", "str d5, [{at}]", at = in(reg) at, in("v5") 0_u64);
            assert_eq!(held.read(), 0x1122_3344_5566_7788, "both dropped");
            ALIAS.store(alias, Ordering::SeqCst);
        }
        assert_eq!(FAULTS.load(Ordering::SeqCst) - faults, 6);
        let product = std::hint::black_box(f32::MIN_POSITIVE) * std::hint::black_box(0.5);
        assert_eq!(product, 0.0, "the guest's flushing after the faults");
    }

    /// an access to a page it can't reach goes to the handler, and goes
    /// again once the handler opened it; or, where the system can, goes
    /// through once, the page staying closed, so the next access faults too.
    /// one test, the handler being the process's.
    #[test]
    fn a_fault_in_a_view_goes_to_the_handler() {
        let shared = Shared::new(4 * PAGE_SIZE).unwrap();
        let mut view = View::new().unwrap();
        view.map(0x0800_0000, &shared, 0, 4 * PAGE_SIZE, Access::Read).unwrap();
        view.protect(0x0800_2000, PAGE_SIZE, Access::None).unwrap();
        let base = view.base();
        *VIEW.lock().unwrap() = Some(view);
        on_fault(open).unwrap();
        // SAFETY: a mapped page, read-only until the handler opens it
        unsafe { std::ptr::write_volatile(base.add(0x0800_1010), 5) };
        assert_eq!(FAULTED.load(Ordering::SeqCst), 0x0800_1010);
        assert_eq!(LAST_WRITE.load(Ordering::SeqCst), 1);
        // SAFETY: as above
        assert_eq!(unsafe { *shared.as_ptr().add(0x1010) }, 5);

        if ONCE {
            // SAFETY: the shared memory's third page
            ALIAS.store(unsafe { shared.as_ptr().add(0x2000) } as usize, Ordering::SeqCst);
            FAULTS.store(0, Ordering::SeqCst);
            // SAFETY: a mapped page of no access, let through once each time
            unsafe {
                std::ptr::write_volatile(base.add(0x0800_2008).cast::<u32>(), 0x1234_5678);
                assert_eq!(LAST_WRITE.load(Ordering::SeqCst), 1);
                assert_eq!(std::ptr::read_volatile(base.add(0x0800_2008).cast::<u32>()), 0x1234_5678);
                assert_eq!(LAST_WRITE.load(Ordering::SeqCst), 0);
                assert_eq!(shared.as_ptr().add(0x2008).cast::<u32>().read(), 0x1234_5678);
            }
            assert_eq!(FAULTS.load(Ordering::SeqCst), 2, "the page stayed closed between the two accesses");
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the page let through once, and the memory it is of
            unsafe {
                vector_registers_go_through_once(base.add(0x0800_2000), shared.as_ptr().add(0x2000));
            }
            ALIAS.store(0, Ordering::SeqCst);
        }
        *VIEW.lock().unwrap() = None;
    }

    /// the loads and stores AArch64 code makes, as an assembler writes
    /// them, with the registers holding their number times 0x100.
    #[test]
    fn a64_transfers_decode() {
        use a64::{decode, loaded, Load, Transfer};
        let register = |n: usize| if n == 31 { 0x7000 } else { n as u64 * 0x100 };
        let t = |address: u64, bytes: usize, load: Option<Load>, data: usize, writeback: Option<(usize, u64)>| Some(Transfer { address, bytes, load, data, vector: false, writeback });
        let v = |address: u64, bytes: usize, load: Option<Load>, data: usize| Some(Transfer { address, bytes, load, data, vector: true, writeback: None });
        let cases: [(u32, &str, Option<Transfer>); 25] = [
            (0xB861_4A80, "ldr w0, [x20, w1, uxtw]", t(0x1400 + 0x100, 4, Some(Load::Zero), 0, None)),
            (0xB821_4A83, "str w3, [x20, w1, uxtw]", t(0x1500, 4, None, 3, None)),
            (0x3869_6A85, "ldrb w5, [x20, x9]", t(0x1400 + 0x900, 1, Some(Load::Zero), 5, None)),
            (0x7900_0C46, "strh w6, [x2, #6]", t(0x206, 2, None, 6, None)),
            (0xF940_0907, "ldr x7, [x8, #16]", t(0x810, 8, Some(Load::Zero), 7, None)),
            (0xB85F_D149, "ldur w9, [x10, #-3]", t(0xA00 - 3, 4, Some(Load::Zero), 9, None)),
            (0xB81F_F18B, "stur w11, [x12, #-1]", t(0xC00 - 1, 4, None, 11, None)),
            (0x3980_05CD, "ldrsb x13, [x14, #1]", t(0xE01, 1, Some(Load::Signed64), 13, None)),
            (0x78F1_DA0F, "ldrsh w15, [x16, w17, sxtw #1]", t(0x1000 + 0x2200, 2, Some(Load::Signed32), 15, None)),
            (0xB8A2_5A72, "ldrsw x18, [x19, w2, uxtw #2]", t(0x1300 + 0x800, 4, Some(Load::Signed64), 18, None)),
            (0xB800_4C20, "str w0, [x1, #4]!", t(0x104, 4, None, 0, Some((1, 0x104)))),
            (0xB85F_8462, "ldr w2, [x3], #-8", t(0x300, 4, Some(Load::Zero), 2, Some((3, 0x300 - 8)))),
            (0x3900_0FFF, "strb wzr, [sp, #3]", t(0x7003, 1, None, 31, None)),
            (0xB866_78A4, "ldr w4, [x5, x6, lsl #2]", t(0x500 + 0x1800, 4, Some(Load::Zero), 4, None)),
            (0x7876_CAB4, "ldrh w20, [x21, w22, sxtw]", t(0x1500 + 0x1600, 2, Some(Load::Zero), 20, None)),
            (0x78DF_E041, "ldursh w1, [x2, #-2]", t(0x200 - 2, 2, Some(Load::Signed32), 1, None)),
            (0x2940_0440, "ldp w0, w1, [x2]", None),
            (0x885F_7C20, "ldxr w0, [x1]", None),
            (0xBD40_0020, "ldr s0, [x1]", v(0x100, 4, Some(Load::Zero), 0)),
            (0xBC21_4A83, "str s3, [x20, w1, uxtw]", v(0x1500, 4, None, 3)),
            (0xFD40_0422, "ldr d2, [x1, #8]", v(0x108, 8, Some(Load::Zero), 2)),
            (0x3DC0_0020, "ldr q0, [x1]", None),
            (0x3D80_0020, "str q0, [x1]", None),
            (0xB820_0041, "ldadd w0, w1, [x2]", None),
            (0xF980_0000, "prfm pldl1keep, [x0]", None),
        ];
        for (instruction, text, want) in cases {
            assert_eq!(decode(instruction, register), want, "{text}");
        }
        // a negative index sign-extended, and what loads leave
        let negative = |n: usize| if n == 17 { 0xFFFF_FFFE } else { 0x1000 };
        assert_eq!(decode(0x78F1_DA0F, negative).unwrap().address, 0x1000 - 4);
        assert_eq!(loaded(0x80, 1, Load::Signed32), 0xFFFF_FF80);
        assert_eq!(loaded(0x80, 1, Load::Signed64), 0xFFFF_FFFF_FFFF_FF80);
        assert_eq!(loaded(0x8000_0000, 4, Load::Signed64), 0xFFFF_FFFF_8000_0000);
        assert_eq!(loaded(0x80, 1, Load::Zero), 0x80);
    }
}
