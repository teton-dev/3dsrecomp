//! flush-to-zero on AArch64, where the processor does the guest's: the FZ
//! bit of its FPCR follows the guest's FPSCR while guest code runs,
//! recompiled or interpreted, and is off while the host's own code does.
//! code for other processors flushes its results itself, and there is
//! nothing to do for it here.

/// the flush-to-zero bit, the same one in FPSCR and FPCR.
pub const FZ: u32 = 1 << 24;

/// has the processor flush as asked until it is dropped, and then as before.
#[must_use]
pub struct Flushing {
    #[cfg(target_arch = "aarch64")]
    before: u64,
}

impl Flushing {
    /// for guest code, which may change it on the way.
    #[inline(always)]
    pub fn guest(fpscr: u32) -> Flushing {
        let flushing = Flushing {
            #[cfg(target_arch = "aarch64")]
            before: read(),
        };
        follow(fpscr);
        flushing
    }

    /// for the host's own code, called from the guest's.
    #[inline(always)]
    pub fn host() -> Flushing {
        Flushing::guest(0)
    }
}

impl Drop for Flushing {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(target_arch = "aarch64")]
        if read() != self.before {
            write(self.before);
        }
    }
}

/// has the processor flush as fpscr says, after the guest wrote it.
#[inline(always)]
pub fn follow(fpscr: u32) {
    #[cfg(target_arch = "aarch64")]
    {
        let now = read();
        let wanted = now & !u64::from(FZ) | u64::from(fpscr & FZ);
        if now != wanted {
            write(wanted);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = fpscr;
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn read() -> u64 {
    let fpcr: u64;
    // SAFETY: a register user code can read
    unsafe { std::arch::asm!("mrs {}, fpcr", out(reg) fpcr, options(nostack, preserves_flags)) };
    fpcr
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn write(fpcr: u64) {
    // SAFETY: a register user code can write, which only FZ changes in
    unsafe { std::arch::asm!("msr fpcr, {}", in(reg) fpcr, options(nostack, preserves_flags)) };
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;
    use std::hint::black_box;

    /// whether the processor flushes, by a subnormal product and by a
    /// subnormal operand.
    fn flushes() -> bool {
        let product = black_box(f32::MIN_POSITIVE) * black_box(0.5);
        let doubled = black_box(f32::from_bits(0x0040_0000)) * black_box(2.0);
        assert_eq!(product == 0.0, doubled == 0.0);
        product == 0.0
    }

    #[test]
    fn the_processor_flushes_for_the_guest_and_not_for_the_host() {
        assert!(!flushes());
        {
            let _guest = Flushing::guest(FZ);
            assert!(flushes());
            {
                let _host = Flushing::host();
                assert!(!flushes());
            }
            assert!(flushes(), "the guest's again after the host's code");
            follow(!FZ);
            assert!(!flushes(), "the guest turned it off");
            follow(FZ);
            assert!(flushes());
        }
        assert!(!flushes(), "as it was before the guest");
    }
}
