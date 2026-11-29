//! `VICTORY_TIME_STEP_MAX=<seconds>`: the largest frame delta the title will advance its world by.
//!
//! The title clamps every timer's step to `[0, 1/15]` s, so below 15 fps its simulation runs in
//! slow motion: at 8 fps a frame advances the world by 1/15 s rather than 1/8 s, and the world
//! moves at half speed. The console never sees this (it holds 30 fps), and neither does a host
//! fast enough not to drop under 15, which is why it only shows in the heaviest moments here.
//!
//! The clamp is one function, `image+0x8df00..0x8e040`, which fills a table of timers, so lifting
//! it lifts all of them at once (a fork that lifts it reports the same: "all seven clamped
//! timers"). Its heart is
//!
//! ```text
//! image+0x8df76  c5 fa 10 05   vmovss xmm0, [image+0x6159ec0]   ; the 1/15
//! image+0x8df89  c5 f8 2e ..   vcmpltss xmm1, xmm6, 0
//! image+0x8df8e  c5 fa 5d c6   vminss  xmm0, xmm0, xmm6
//! image+0x8df92  c5 f0 55 f0   vandnps xmm6, xmm1, xmm0         ; x = (x < 0) ? 0 : min(1/15, x)
//! ```
//!
//! so the bound is the constant that `vmovss` loads. This rewrites that instruction's `disp32` to
//! another float already in the image, which keeps the instruction eight bytes long (nothing
//! shifts) and leaves the copy of 1/15 that the image's other 65 references read untouched.
//!
//! Applied before the title's entry point runs, so none of the function has been translated yet:
//! a patch to code behind a live translation is a patch the CPU may never see.
//!
//! A guess, and marked as one: that `image+0x8df76` is the only bound on the frame delta. It is
//! the only `min` against 1/15 in the image (a scan of every RIP-relative reference to all five
//! copies of the constant finds no other), but a second bound expressed another way would cap the
//! result regardless of this one. The bytes are checked before they are written, so a build in
//! which the site has moved is left alone rather than corrupted.

use crate::native::image::NativeImage;

/// The clamp's `vmovss xmm0, [rip + disp32]`, as an offset from the image's base.
const SITE: usize = 0x8df76;

/// The four bytes of that instruction before its displacement: `c5 fa 10 05`.
const OPCODE: [u8; 4] = [0xc5, 0xfa, 0x10, 0x05];

/// The instruction's length, which the patch keeps.
const LENGTH: usize = 8;

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const PROT_EXEC: i32 = 4;

unsafe extern "C" {
    fn mprotect(addr: *mut std::ffi::c_void, len: usize, prot: i32) -> i32;
}

/// The largest step asked for, or `None` when the switch is unset, unreadable or out of range.
fn max_seconds() -> Option<f32> {
    let text = std::env::var("VICTORY_TIME_STEP_MAX").ok()?;
    parse_max(&text)
}

/// `VICTORY_TIME_STEP_MAX=<seconds>`. A step of 0 or less would stop the world, and one of
/// seconds is indistinguishable from a hang, so only a plausible frame budget is taken.
fn parse_max(text: &str) -> Option<f32> {
    let seconds: f32 = text.trim().parse().ok()?;
    (seconds.is_finite() && (0.001..=10.0).contains(&seconds)).then_some(seconds)
}

/// The displacement that makes the instruction at `next` (its address after the instruction)
/// load the float at `target`, or `None` when they are too far apart for a 32-bit displacement.
fn displacement(next: usize, target: usize) -> Option<i32> {
    i32::try_from(target as i64 - next as i64).ok()
}

/// Lifts the title's frame-delta clamp to `VICTORY_TIME_STEP_MAX` seconds, if it is set and the
/// site holds the instruction this was written for.
///
/// # Safety
/// `image` must be the mapped title image, and this must run before the title's code does.
pub unsafe fn lift(image: &NativeImage) {
    let Some(after) = max_seconds() else { return };
    let base = image.base();
    let Some(site) = base.checked_add(SITE) else {
        return;
    };
    // SAFETY: the site is inside the mapped image, and its first eight bytes are readable: it is
    // an instruction in the image's own code section.
    let bytes = unsafe { std::slice::from_raw_parts(site as *const u8, LENGTH) };
    if bytes[..4] != OPCODE {
        tracing::warn!(
            at = format_args!("{:#x}", site),
            found = format_args!("{:02x?}", &bytes[..4]),
            "VICTORY_TIME_STEP_MAX: the frame-delta clamp is not where it was expected; the step is \
             left as the title has it"
        );
        return;
    }
    // The float to point at: one the image already holds, so no page is added to it and nothing
    // else that reads a 1/15 sees a different number.
    let want = after.to_le_bytes();
    // SAFETY: the whole image is mapped and readable.
    let image_bytes = unsafe { std::slice::from_raw_parts(base as *const u8, image.len()) };
    let Some(offset) = image_bytes.windows(4).position(|w| w == want) else {
        tracing::warn!(
            seconds = after,
            "VICTORY_TIME_STEP_MAX: the image holds no float of that value to point the clamp at, so \
             the step is left as the title has it; try a value the title itself uses, such as 0.25"
        );
        return;
    };
    let target = base + offset;
    let Some(disp) = displacement(site + LENGTH, target) else {
        tracing::warn!(
            "VICTORY_TIME_STEP_MAX: the float is out of reach of the instruction's displacement"
        );
        return;
    };
    let page = site & !0xfff;
    // SAFETY: the image's own code page; it is mapped read-only until now and readable either way.
    if unsafe {
        mprotect(
            page as *mut std::ffi::c_void,
            0x1000,
            PROT_READ | PROT_WRITE,
        )
    } != 0
    {
        tracing::warn!(
            "VICTORY_TIME_STEP_MAX: the code page could not be made writable ({}); the step is left \
             as the title has it",
            std::io::Error::last_os_error()
        );
        return;
    }
    // SAFETY: the displacement's four bytes, inside the page just made writable.
    unsafe { std::ptr::write_unaligned((site + 4) as *mut i32, disp) };
    // SAFETY: the same page, put back the way the image had it.
    if unsafe { mprotect(page as *mut std::ffi::c_void, 0x1000, PROT_READ | PROT_EXEC) } != 0 {
        tracing::warn!(
            "VICTORY_TIME_STEP_MAX: the code page could not be made executable again ({})",
            std::io::Error::last_os_error()
        );
    }
    tracing::info!(
        seconds = after,
        float_at = format_args!("{offset:#x}"),
        "VICTORY_TIME_STEP_MAX: the title's frame-delta clamp lifted, so below 15 fps the world \
         advances a whole frame rather than slow motion (a guess: the site is documented in \
         docs/native-host.md)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a plausible frame budget is taken, and a typo leaves the title as it was.
    #[test]
    fn a_time_step_switch_takes_seconds_in_range() {
        assert_eq!(parse_max("0.25"), Some(0.25));
        assert_eq!(parse_max(" 0.1 "), Some(0.1));
        assert_eq!(parse_max("0"), None);
        assert_eq!(parse_max("-1"), None);
        assert_eq!(parse_max("11"), None);
        assert_eq!(parse_max("nan"), None);
        assert_eq!(parse_max("inf"), None);
        assert_eq!(parse_max("fast"), None);
        assert_eq!(parse_max(""), None);
    }

    /// The displacement is measured from the instruction after the one it belongs to, and a float
    /// too far away is refused rather than truncated into a wrong address.
    #[test]
    fn the_displacement_is_from_the_next_instruction() {
        // A target four bytes forward of the instruction's end is a displacement of four.
        assert_eq!(displacement(0x1_0000_0000, 0x1_0000_0004), Some(4));
        // And one behind it is negative.
        assert_eq!(displacement(0x1_0000_0000, 0x0_ffff_fffc), Some(-4));
        // Two gigabytes is out of reach of a 32-bit displacement either way.
        assert_eq!(displacement(0x1_0000_0000, 0x1_9000_0000), None);
        assert_eq!(displacement(0x1_0000_0000, 0x0_6000_0000), None);
    }

    /// The bytes the patch looks for are the clamp's load, so a build whose site moved is left
    /// alone: this pins what "the site" means without needing a title image.
    #[test]
    fn the_site_is_a_movss_from_rip() {
        assert_eq!(OPCODE, [0xc5, 0xfa, 0x10, 0x05]);
        assert_eq!(
            LENGTH, 8,
            "the instruction the patch rewrites is eight bytes long"
        );
        assert_eq!(
            SITE % 0x1000,
            0xf76,
            "the site is in the page the patch protects"
        );
    }
}
