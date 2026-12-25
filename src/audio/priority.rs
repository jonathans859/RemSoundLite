//! Keeping the audio threads on time while other programs keep the processor busy.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};
use windows::core::w;

/// While this lives, Windows schedules the thread that made it ahead of ordinary work (the
/// Multimedia Class Scheduler's "Pro Audio" task, which players and recorders use too). If
/// Windows refuses, the thread simply runs at its normal priority.
pub struct AudioPriority(Option<HANDLE>);

impl AudioPriority {
    pub fn for_this_thread() -> Self {
        let mut task = 0;
        Self(unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.ok())
    }
}

impl Drop for AudioPriority {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "depends on the Windows audio services, which CI machines may not run"]
    fn windows_grants_it() {
        assert!(AudioPriority::for_this_thread().0.is_some());
    }
}
