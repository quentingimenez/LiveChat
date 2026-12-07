//! COM initialisation for the length of one call.
#![allow(unsafe_code)]

use std::marker::PhantomData;

use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT};

/// Initialises COM on this thread and undoes it on drop. A thread already
/// initialised in the other model (`RPC_E_CHANGED_MODE`) keeps its model:
/// COM still works there, and this scope leaves it alone.
pub struct ComScope {
    owned: bool,
    /// Not `Send`: `CoUninitialize` must run on the initialising thread.
    _thread: PhantomData<*const ()>,
}

impl ComScope {
    pub fn new(model: COINIT) -> ComScope {
        // SAFETY: plain call; balanced by `CoUninitialize` in `drop` when it
        // succeeded (S_OK or S_FALSE).
        let owned = unsafe { CoInitializeEx(None, model) }.is_ok();
        ComScope {
            owned,
            _thread: PhantomData,
        }
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: balances the successful `CoInitializeEx` of `new`, on
            // the same thread (the scope is not `Send`).
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED};

    use super::ComScope;

    #[test]
    fn a_scope_gives_the_thread_back_when_it_ends() {
        std::thread::spawn(|| {
            drop(ComScope::new(COINIT_MULTITHREADED));
            // Still in the multithreaded apartment, the thread could not
            // enter a single-threaded one (RPC_E_CHANGED_MODE).
            assert!(ComScope::new(COINIT_APARTMENTTHREADED).owned);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_thread_in_the_other_model_keeps_it() {
        std::thread::spawn(|| {
            let first = ComScope::new(COINIT_APARTMENTTHREADED);
            let other = ComScope::new(COINIT_MULTITHREADED);
            assert!(first.owned);
            assert!(!other.owned);
        })
        .join()
        .unwrap();
    }
}
