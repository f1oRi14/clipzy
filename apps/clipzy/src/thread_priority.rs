//! Keeps clipzy's short real-time threads scheduled while a game uses the CPU.
//!
//! These threads sleep almost all the time and do little work per wake-up, so
//! running them on time costs the game nothing noticeable. Running them late
//! loses audio or video.

use parking_lot::Mutex;
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::Threading::{
            ABOVE_NORMAL_PRIORITY_CLASS, AvRevertMmThreadCharacteristics,
            AvSetMmThreadCharacteristicsW, GetCurrentProcess, GetCurrentThread, GetPriorityClass,
            NORMAL_PRIORITY_CLASS, PROCESS_CREATION_FLAGS, SetPriorityClass, SetThreadPriority,
            THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_LOWEST, THREAD_PRIORITY_NORMAL,
        },
    },
    core::{PCWSTR, w},
};

#[derive(Debug, Clone, Copy)]
pub enum RealtimeTask {
    Audio,
    Capture,
}

impl RealtimeTask {
    /// Task profiles that Windows registers for its multimedia scheduler.
    fn profile(self) -> PCWSTR {
        match self {
            Self::Audio => w!("Audio"),
            Self::Capture => w!("Capture"),
        }
    }
}

enum Applied {
    Multimedia(HANDLE),
    /// The multimedia scheduler is missing or disabled on some modified
    /// Windows installs.
    Highest,
    Unchanged,
}

/// Priority of the current thread. Dropping it restores the normal one. It
/// holds a raw handle, so it cannot move to another thread.
pub struct RealtimeThread(Applied);

impl RealtimeThread {
    pub fn enter(task: RealtimeTask) -> Self {
        let mut task_index = 0_u32;
        // SAFETY: the profile is a static string and the index outlives the call.
        match unsafe { AvSetMmThreadCharacteristicsW(task.profile(), &mut task_index) } {
            Ok(handle) => Self(Applied::Multimedia(handle)),
            Err(error) => {
                // SAFETY: the pseudo-handle always refers to this thread.
                let raised =
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                let applied = if raised.is_ok() {
                    Applied::Highest
                } else {
                    Applied::Unchanged
                };
                let priority = Self(applied);
                tracing::warn!(
                    ?task,
                    %error,
                    fallback = priority.label(),
                    "Windows multimedia scheduling is unavailable"
                );
                priority
            }
        }
    }

    pub fn label(&self) -> &'static str {
        match self.0 {
            Applied::Multimedia(_) => "multimedia",
            Applied::Highest => "highest",
            Applied::Unchanged => "normal",
        }
    }
}

impl Drop for RealtimeThread {
    fn drop(&mut self) {
        // SAFETY: the value cannot leave the thread that created it.
        let _ = match self.0 {
            Applied::Multimedia(handle) => unsafe { AvRevertMmThreadCharacteristics(handle) },
            Applied::Highest => unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL)
            },
            Applied::Unchanged => Ok(()),
        };
    }
}

/// Clips being recorded by a hardware encoder in this process.
static HARDWARE_ENCODERS: Mutex<usize> = Mutex::new(0);

/// Keeps the whole process slightly above games while a hardware encoder works.
///
/// The encoder's driver and Media Foundation use threads of their own, which
/// `RealtimeThread` cannot reach. With a busy processor they waited up to a
/// second for their turn, the encoder stopped and frames were lost. All of them
/// together use about one percent of the processor. The software encoder does
/// heavy work, so it must not use this.
pub struct HardwareEncoderPriority(());

impl HardwareEncoderPriority {
    pub fn enter() -> Self {
        let mut encoders = HARDWARE_ENCODERS.lock();
        *encoders += 1;
        if *encoders == 1 {
            let raised =
                replace_process_priority(NORMAL_PRIORITY_CLASS, ABOVE_NORMAL_PRIORITY_CLASS);
            tracing::info!(raised, "Process priority for the hardware encoder");
        }
        Self(())
    }
}

impl Drop for HardwareEncoderPriority {
    fn drop(&mut self) {
        let mut encoders = HARDWARE_ENCODERS.lock();
        *encoders -= 1;
        if *encoders == 0 {
            replace_process_priority(ABOVE_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS);
        }
    }
}

/// Changes the priority only from the expected one, to respect a priority that
/// the person chose in Task Manager.
fn replace_process_priority(from: PROCESS_CREATION_FLAGS, to: PROCESS_CREATION_FLAGS) -> bool {
    // SAFETY: the pseudo-handle always refers to this process.
    unsafe {
        let process = GetCurrentProcess();
        GetPriorityClass(process) == from.0 && SetPriorityClass(process, to).is_ok()
    }
}

/// Runs `work` without taking the processor from a game, even while the process
/// has the priority of `HardwareEncoderPriority`.
pub fn at_game_priority<T>(work: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: the pseudo-handle always refers to this thread.
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) };
        }
    }
    // The lowest level of the raised class is the normal level of a game.
    // SAFETY: the pseudo-handles always refer to this process and thread.
    let _restore = unsafe {
        (GetPriorityClass(GetCurrentProcess()) == ABOVE_NORMAL_PRIORITY_CLASS.0
            && SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST).is_ok())
        .then_some(Restore)
    };
    work()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetThreadPriority};

    #[test]
    fn the_process_is_raised_only_while_a_hardware_encoder_works() {
        // SAFETY: the pseudo-handle always refers to this process.
        let class = || unsafe { GetPriorityClass(GetCurrentProcess()) };
        // SAFETY: the pseudo-handle always refers to this thread.
        let thread = || unsafe { GetThreadPriority(GetCurrentThread()) };
        // The test may have inherited another priority from its shell.
        // SAFETY: the pseudo-handle always refers to this process.
        unsafe { SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS) }.unwrap();

        let first = HardwareEncoderPriority::enter();
        let second = HardwareEncoderPriority::enter();
        drop(first);
        assert_eq!(class(), ABOVE_NORMAL_PRIORITY_CLASS.0);
        assert_eq!(at_game_priority(thread), THREAD_PRIORITY_LOWEST.0);
        assert_eq!(thread(), THREAD_PRIORITY_NORMAL.0);

        drop(second);
        assert_eq!(class(), NORMAL_PRIORITY_CLASS.0);
        assert_eq!(at_game_priority(thread), THREAD_PRIORITY_NORMAL.0);

        // A priority chosen by the person stays.
        // SAFETY: the pseudo-handle always refers to this process.
        unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) }.unwrap();
        let encoder = HardwareEncoderPriority::enter();
        assert_eq!(class(), BELOW_NORMAL_PRIORITY_CLASS.0);
        drop(encoder);
        assert_eq!(class(), BELOW_NORMAL_PRIORITY_CLASS.0);
        // SAFETY: the pseudo-handle always refers to this process.
        unsafe { SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS) }.unwrap();
    }
    #[test]
    fn every_task_raises_the_thread_priority() {
        for task in [RealtimeTask::Audio, RealtimeTask::Capture] {
            let priority = RealtimeThread::enter(task);
            assert_ne!(priority.label(), "normal", "{task:?}");
        }
    }
}
