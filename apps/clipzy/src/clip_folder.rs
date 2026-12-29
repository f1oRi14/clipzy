//! Decides where a clip can be written.
//!
//! The chosen folder may live on a drive that was unplugged, may be read-only,
//! or may have no space left. A replay cannot be recorded again, so clipzy
//! falls back to the desktop and only then reports a failure.

use std::{
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use tempfile::Builder;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        directory: *const u16,
        available_to_user: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
}

const ERROR_HANDLE_DISK_FULL: i32 = 39;
const ERROR_DISK_FULL: i32 = 112;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderProblem {
    /// Missing drive, no permission, or a path that cannot be a folder.
    Unavailable,
    DiskFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedIn {
    ChosenFolder,
    Desktop,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SaveFailure {
    /// `None` when both folders were fine and the clip itself failed.
    pub problem: Option<FolderProblem>,
    pub details: String,
}

/// Runs `save` with a path in the chosen folder and, if that fails, with a path
/// of the same name on the desktop.
pub fn save_with_desktop_fallback<T>(
    chosen_path: &Path,
    desktop: Option<&Path>,
    required_bytes: u64,
    mut save: impl FnMut(&Path) -> Result<T, String>,
) -> Result<(T, SavedIn), SaveFailure> {
    let chosen_folder = chosen_path.parent().unwrap_or(Path::new(""));
    let mut attempt = |folder: &Path, path: &Path| {
        prepare(folder, required_bytes)
            .map_err(|(problem, error)| (Some(problem), error))
            .and_then(|()| {
                save(path).map_err(|error| {
                    // The drive may have failed or filled up while writing.
                    let problem = if reports_full_disk(&error) {
                        Some(FolderProblem::DiskFull)
                    } else {
                        prepare(folder, required_bytes)
                            .err()
                            .map(|(problem, _)| problem)
                    };
                    (problem, error)
                })
            })
    };

    let (chosen_problem, chosen_error) = match attempt(chosen_folder, chosen_path) {
        Ok(result) => return Ok((result, SavedIn::ChosenFolder)),
        Err(failure) => failure,
    };
    let mut problems = vec![chosen_problem];
    let mut details = format!("chosen folder: {chosen_error}");

    if let Some(desktop) = desktop.filter(|desktop| *desktop != chosen_folder) {
        tracing::warn!(
            folder = %chosen_folder.display(),
            problem = ?chosen_problem,
            error = %chosen_error,
            "The clip could not be saved in the chosen folder; trying the desktop"
        );
        let stem = chosen_path
            .file_stem()
            .map_or_else(|| "clipzy".into(), |stem| stem.to_string_lossy());
        match attempt(desktop, &unused_clip_path(desktop, &stem)) {
            Ok(result) => return Ok((result, SavedIn::Desktop)),
            Err((problem, error)) => {
                problems.push(problem);
                details.push_str(&format!("; desktop: {error}"));
            }
        }
    }

    // Running out of space is the one cause the user can fix right away.
    let problem = if problems.contains(&Some(FolderProblem::DiskFull)) {
        Some(FolderProblem::DiskFull)
    } else {
        problems.into_iter().flatten().next()
    };
    Err(SaveFailure { problem, details })
}

/// First path named after `stem` that does not exist in `folder` yet.
pub fn unused_clip_path(folder: &Path, stem: &str) -> PathBuf {
    (0_u32..)
        .map(|sequence| {
            folder.join(if sequence == 0 {
                format!("{stem}.mp4")
            } else {
                format!("{stem} ({sequence:03}).mp4")
            })
        })
        .find(|path| !path.exists())
        .expect("an unused clip name exists")
}

/// Whether a clip could be saved in `folder` now, without creating it. A folder
/// that does not exist yet counts as available when its drive does.
pub fn is_available(folder: &Path) -> bool {
    if folder.is_dir() {
        return check_writable(folder).map_err(classify) != Err(FolderProblem::Unavailable);
    }
    !folder.exists() && folder.ancestors().skip(1).any(Path::is_dir)
}

/// Creates `folder` if needed and checks that it can hold `required_bytes`.
fn prepare(folder: &Path, required_bytes: u64) -> Result<(), (FolderProblem, String)> {
    std::fs::create_dir_all(folder)
        .and_then(|()| check_writable(folder))
        .map_err(|error| {
            let message = error.to_string();
            (classify(error), message)
        })?;
    match free_bytes(folder) {
        Some(free) if free < required_bytes => Err((
            FolderProblem::DiskFull,
            format!("{required_bytes} bytes are needed and {free} are free"),
        )),
        _ => Ok(()),
    }
}

fn check_writable(folder: &Path) -> io::Result<()> {
    Builder::new()
        .prefix(".clipzy-check-")
        .tempfile_in(folder)
        .map(drop)
}

fn classify(error: io::Error) -> FolderProblem {
    if matches!(
        error.raw_os_error(),
        Some(ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL)
    ) {
        FolderProblem::DiskFull
    } else {
        FolderProblem::Unavailable
    }
}

/// Deleting the partial clip gives its space back, so the drive no longer looks
/// full afterwards. The error of the failed write still carries its code, in the
/// form that Rust or Windows (`HRESULT`) prints it.
fn reports_full_disk(error: &str) -> bool {
    error.contains("(os error 112)") || error.contains("0x80070070")
}

fn free_bytes(folder: &Path) -> Option<u64> {
    let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: `path` is null-terminated and outlives the call; the unused
    // results are optional.
    let succeeded = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (succeeded != 0).then_some(available)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_clip(path: &Path) -> Result<PathBuf, String> {
        std::fs::write(path, b"clip").map_err(|error| error.to_string())?;
        Ok(path.to_owned())
    }

    /// A folder below a regular file can never be created.
    fn impossible_folder(root: &Path) -> PathBuf {
        let file = root.join("not-a-folder");
        std::fs::write(&file, b"x").unwrap();
        file.join("clips")
    }

    #[test]
    fn clip_goes_to_the_chosen_folder_even_if_it_was_deleted() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("deleted").join("clips");
        let desktop = root.path().join("desktop");
        let result =
            save_with_desktop_fallback(&folder.join("clip.mp4"), Some(&desktop), 4, write_clip);
        assert_eq!(result, Ok((folder.join("clip.mp4"), SavedIn::ChosenFolder)));
        assert!(!desktop.exists());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    }

    #[test]
    fn clip_goes_to_the_desktop_without_replacing_another_one() {
        let root = tempfile::tempdir().unwrap();
        let desktop = root.path().join("desktop");
        std::fs::create_dir(&desktop).unwrap();
        std::fs::write(desktop.join("clip.mp4"), b"older").unwrap();
        let chosen = impossible_folder(root.path()).join("clip.mp4");
        let result = save_with_desktop_fallback(&chosen, Some(&desktop), 4, write_clip);
        assert_eq!(
            result,
            Ok((desktop.join("clip (001).mp4"), SavedIn::Desktop))
        );
        assert_eq!(std::fs::read(desktop.join("clip.mp4")).unwrap(), b"older");
    }

    #[test]
    fn a_failure_while_writing_also_uses_the_desktop() {
        let root = tempfile::tempdir().unwrap();
        let (chosen, desktop) = (root.path().join("clips"), root.path().join("desktop"));
        let result =
            save_with_desktop_fallback(&chosen.join("clip.mp4"), Some(&desktop), 4, |path| {
                if path.starts_with(&chosen) {
                    Err("the device was removed".to_owned())
                } else {
                    write_clip(path)
                }
            });
        assert_eq!(result, Ok((desktop.join("clip.mp4"), SavedIn::Desktop)));
    }

    #[test]
    fn failures_name_their_cause() {
        let root = tempfile::tempdir().unwrap();
        let good = root.path().join("clips").join("clip.mp4");
        let desktop = root.path().join("desktop");
        let mut attempts = 0;
        let full = save_with_desktop_fallback(&good, Some(&desktop), u64::MAX, |_| {
            attempts += 1;
            Ok(())
        });
        assert_eq!(full.unwrap_err().problem, Some(FolderProblem::DiskFull));
        assert_eq!(attempts, 0);

        let broken = save_with_desktop_fallback(&good, Some(&desktop), 1, |_| {
            Err::<(), _>("bad video".to_owned())
        });
        assert_eq!(broken.unwrap_err().problem, None);

        let full = windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(
            ERROR_DISK_FULL as u32,
        ));
        for error in [
            io::Error::from_raw_os_error(ERROR_DISK_FULL).to_string(),
            full.to_string(),
        ] {
            let result = save_with_desktop_fallback(&good, None, 1, |_| {
                Err::<(), _>(format!("Could not write: {error}"))
            });
            assert_eq!(result.unwrap_err().problem, Some(FolderProblem::DiskFull));
        }

        let missing = impossible_folder(root.path()).join("clip.mp4");
        let missing = save_with_desktop_fallback(&missing, None, 1, |_| Ok(()));
        assert_eq!(
            missing.unwrap_err().problem,
            Some(FolderProblem::Unavailable)
        );
        assert_eq!(
            classify(io::Error::from_raw_os_error(ERROR_DISK_FULL)),
            FolderProblem::DiskFull
        );
    }

    #[test]
    fn availability_check_does_not_create_the_folder() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("clips");
        assert!(is_available(&folder));
        assert!(!folder.exists());
        std::fs::create_dir(&folder).unwrap();
        assert!(is_available(&folder));
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        std::fs::write(root.path().join("file"), b"x").unwrap();
        assert!(!is_available(&root.path().join("file")));

        let unused_drive = ('D'..='Z')
            .map(|letter| PathBuf::from(format!("{letter}:\\")))
            .find(|drive| !drive.exists());
        if let Some(drive) = unused_drive {
            assert!(!is_available(&drive.join("clips")));
        }
    }
}
