//! Whether a host GPU API call is holding one of the title's threads right
//! now. `victory-hle`'s `Sleep` excludes that time from the title's (#642):
//! a console title never waits on the host's work, but a title's own stall
//! checks — a thread ticking with `Sleep` — count it and end the process.
//! XCL found the same in a retail title (its #505, #232) and its sleep
//! hold (XCL #1288) is the model.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Title threads the host holds right now.
static HELD: AtomicUsize = AtomicUsize::new(0);

/// True while at least one host GPU API call holds a title thread.
pub fn title_held() -> bool {
    HELD.load(Ordering::Acquire) > 0
}

/// Marks a host GPU API call as holding a title thread for its lifetime:
/// a pipeline build through the shader converter, whose seconds must not
/// become the title's.
pub struct Hold(());

impl Hold {
    pub fn held() -> Hold {
        HELD.fetch_add(1, Ordering::AcqRel);
        Hold(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        HELD.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod hold_tests {
    use super::*;

    /// One test at a time: they share the counter.
    fn turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn a_hold_marks_its_lifetime() {
        let _turn = turn();
        assert!(!title_held());
        {
            let _hold = Hold::held();
            assert!(title_held());
        }
        assert!(!title_held());
    }

    #[test]
    fn holds_nest() {
        let _turn = turn();
        assert!(!title_held());
        let a = Hold::held();
        let b = Hold::held();
        assert!(title_held());
        drop(b);
        assert!(title_held());
        drop(a);
        assert!(!title_held());
    }
}
