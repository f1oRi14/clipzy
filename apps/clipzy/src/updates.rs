//! Looks for new versions on GitHub and installs them when the user asks.
//!
//! Windows lets a running program be renamed. The new one takes its place, starts,
//! and waits for the old one to close.

use std::{
    cell::Cell,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use serde::Deserialize;
use slint::ComponentHandle;
use windows::Win32::{
    Globalization::GetUserDefaultUILanguage,
    Security::Cryptography::{
        BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash,
        BCryptDestroyHash, BCryptFinishHash, BCryptHashData,
    },
};

use crate::{AppWindow, http, settings::Settings, windows_shell};

const LATEST_RELEASE: &str = "https://api.github.com/repos/f1oRi14/clipzy/releases/latest";
const DOWNLOAD_PAGE: &str = "https://github.com/f1oRi14/clipzy/releases/latest";
/// The file of a release that contains the program alone.
const PROGRAM_FILE: &str = "clipzy.exe";
/// Followed by the process that the new version replaces.
const REPLACES_ARGUMENT: &str = "--replaces";

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// The network may not be ready when Windows starts, so the first retries come soon.
const FIRST_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const FIRST_RETRIES: u32 = 6;
const RETRY_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How often clipzy looks if the game ended, to offer the new version.
const BUSY_INTERVAL: Duration = Duration::from_secs(20);
/// The old version may still be saving a clip.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Update {
    version: String,
    /// The text of the release.
    description: String,
    url: String,
    size: u64,
    sha256: String,
}

/// Shows the update icon when there is a new version, and connects its card. The
/// first time that a version is found, the window opens to offer it: clipzy spends its
/// life in the tray, where nobody would see the icon.
pub fn start(ui: &AppWindow, settings: Settings) {
    let found: Arc<Mutex<Option<Update>>> = Arc::default();
    ui.on_open_download_page(|| {
        if let Err(error) = windows_shell::open_page(DOWNLOAD_PAGE) {
            tracing::warn!(%error, "Could not open the download page");
        }
    });
    let weak = ui.as_weak();
    let update = Arc::clone(&found);
    ui.on_install_update(move || {
        let Some(update) = update.lock().clone() else {
            return;
        };
        if let Some(ui) = weak.upgrade() {
            ui.set_update_failed(false);
            ui.set_update_progress(0);
        }
        let weak = weak.clone();
        std::thread::spawn(move || install_and_restart(&update, &weak));
    });

    let weak = ui.as_weak();
    ui.on_update_postponed(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_update_open(false);
            // Back to the tray, if it was there.
            if OPENED_FROM_TRAY.take() {
                let _ = ui.hide();
            }
        }
    });

    let weak = ui.as_weak();
    let checking = settings.clone();
    let checker = std::thread::spawn(move || {
        let settings = checking;
        let mut failures = 0;
        loop {
            if !settings.checks_for_updates() {
                std::thread::park();
                continue;
            }
            let wait = match latest_update(LATEST_RELEASE, env!("CARGO_PKG_VERSION")) {
                Ok(update) => {
                    failures = 0;
                    // It may have been turned off while GitHub answered.
                    if let Some(update) = update.filter(|_| settings.checks_for_updates()) {
                        tracing::info!(version = update.version, "There is a new version");
                        let version = update.version.clone();
                        let news = news(&update.description, windows_is_in_spanish());
                        *found.lock() = Some(update);
                        let shown_version = version.clone();
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            ui.set_update_version(shown_version.into());
                            ui.set_update_news(news.into());
                        });
                        if settings.is_new_offer(&version) {
                            while windows_shell::something_fills_the_screen() {
                                std::thread::sleep(BUSY_INTERVAL);
                            }
                            settings.save_offer(&version);
                            let _ = weak.upgrade_in_event_loop(|ui| open_card(&ui));
                        }
                    }
                    CHECK_INTERVAL
                }
                Err(error) => {
                    tracing::info!("Could not look for a new version: {error}");
                    failures += 1;
                    if failures <= FIRST_RETRIES {
                        FIRST_RETRY_INTERVAL
                    } else {
                        RETRY_INTERVAL
                    }
                }
            };
            std::thread::park_timeout(wait);
        }
    });

    let weak = ui.as_weak();
    ui.on_check_for_updates_toggled(move |enabled| {
        settings.save_check_for_updates(enabled);
        if !enabled && let Some(ui) = weak.upgrade() {
            ui.set_update_version("".into());
        }
        // Turned on, it looks for a new version right away.
        checker.thread().unpark();
    });
}

thread_local! {
    /// Of the thread of the window.
    static OPENED_FROM_TRAY: Cell<bool> = const { Cell::new(false) };
}

fn open_card(ui: &AppWindow) {
    let window = ui.window();
    if !window.is_visible() {
        OPENED_FROM_TRAY.set(true);
        if let Err(error) = ui.show() {
            tracing::warn!("Could not show the window: {error}");
        }
    }
    window.set_minimized(false);
    ui.set_update_open(true);
}

/// If this process was started by an update, waits for the old version to close.
pub fn wait_for_old_version() {
    let mut arguments = std::env::args().skip_while(|argument| argument != REPLACES_ARGUMENT);
    if let Some(process) = arguments.nth(1).and_then(|id| id.parse().ok())
        && !windows_shell::wait_for_process(process, CLOSE_TIMEOUT)
    {
        tracing::warn!("The old version is still open");
    }
}

/// Deletes the previous version, and a download that did not finish.
pub fn remove_leftovers() {
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    for path in [old_path(&program), new_path(&program)] {
        if path.exists()
            && let Err(error) = fs::remove_file(&path)
        {
            tracing::warn!(%error, path = %path.display(), "Could not delete an old version");
        }
    }
}

fn latest_update(url: &str, current: &str) -> Result<Option<Update>, String> {
    let mut answer = Vec::new();
    http::get(url, |data| {
        answer.extend_from_slice(data);
        Ok(())
    })?;
    newer_release(&answer, current)
}

fn newer_release(answer: &[u8], current: &str) -> Result<Option<Update>, String> {
    let release: Release = serde_json::from_slice(answer)
        .map_err(|error| format!("GitHub sent an unexpected answer: {error}"))?;
    let version = release.tag_name.trim_start_matches('v');
    let number = version_number(version)
        .ok_or_else(|| format!("{:?} is not a version", release.tag_name))?;
    if version_number(current).is_some_and(|current| number <= current) {
        return Ok(None);
    }
    let program = release
        .assets
        .into_iter()
        .find(|asset| asset.name == PROGRAM_FILE)
        .ok_or_else(|| format!("Version {version} has no {PROGRAM_FILE}"))?;
    let sha256 = program
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .ok_or_else(|| format!("Version {version} has no SHA-256"))?;
    Ok(Some(Update {
        version: version.to_owned(),
        description: release.body.unwrap_or_default(),
        url: program.browser_download_url,
        size: program.size,
        sha256: sha256.to_ascii_lowercase(),
    }))
}

/// The list of changes in the text of a release. It is in English first and,
/// after a `---` line, in Spanish.
fn news(description: &str, spanish: bool) -> String {
    let mut languages = description.split("---").map(|text| {
        let changes = text.lines().filter_map(|line| line.strip_prefix("- "));
        changes
            .map(|change| format!("•  {}", change.trim().replace(['*', '`'], "")))
            .collect::<Vec<_>>()
            .join("\n")
    });
    let english = languages.next().unwrap_or_default();
    let translated = languages.next().filter(|text| spanish && !text.is_empty());
    translated.unwrap_or(english)
}

fn windows_is_in_spanish() -> bool {
    const PRIMARY_LANGUAGE: u16 = 0x3ff;
    const SPANISH: u16 = 0x0a;
    let language = unsafe { GetUserDefaultUILanguage() };
    language & PRIMARY_LANGUAGE == SPANISH
}

fn version_number(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.').map(|part| part.parse().ok());
    let number = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(number)
}

fn install_and_restart(update: &Update, weak: &slint::Weak<AppWindow>) {
    let mut shown = 0;
    let result = std::env::current_exe()
        .map_err(|error| format!("Could not locate clipzy: {error}"))
        .and_then(|program| {
            install(&program, update, |percent| {
                if percent > shown {
                    shown = percent;
                    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_update_progress(percent));
                }
            })?;
            restart(&program)
        });
    let failed = result.is_err();
    match result {
        Ok(()) => tracing::info!(version = update.version, "Closing for the new version"),
        Err(error) => tracing::error!("The update failed: {error}"),
    }
    let _ = weak.upgrade_in_event_loop(move |ui| {
        if failed {
            ui.set_update_progress(-1);
            ui.set_update_failed(true);
        } else {
            let _ = slint::quit_event_loop();
        }
    });
}

/// Replaces `program` with the new version. If anything fails, `program` stays.
fn install(program: &Path, update: &Update, on_percent: impl FnMut(i32)) -> Result<(), String> {
    let new = new_path(program);
    if let Err(error) = download(&new, update, on_percent) {
        let _ = fs::remove_file(&new);
        return Err(error);
    }
    let old = old_path(program);
    let _ = fs::remove_file(&old);
    fs::rename(program, &old)
        .map_err(|error| format!("Could not set the old version aside: {error}"))?;
    fs::rename(&new, program).map_err(|error| {
        let _ = fs::rename(&old, program);
        format!("Could not put the new version in place: {error}")
    })
}

fn download(path: &Path, update: &Update, mut on_percent: impl FnMut(i32)) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("Could not write {}: {error}", path.display());
    let mut file = File::create(path).map_err(failed)?;
    let mut hash = Sha256::new()?;
    let mut received = 0;
    http::get(&update.url, |data| {
        received += data.len() as u64;
        if received > update.size {
            return Err("The download is larger than expected".to_owned());
        }
        hash.add(data)?;
        file.write_all(data).map_err(failed)?;
        on_percent((received * 100 / update.size) as i32);
        Ok(())
    })?;
    file.sync_all().map_err(failed)?;
    if hash.finish()? != update.sha256 {
        return Err("The download is damaged".to_owned());
    }
    Ok(())
}

/// Starts the new version, or brings the old one back if it cannot start.
fn restart(program: &Path) -> Result<(), String> {
    Command::new(program)
        .arg(REPLACES_ARGUMENT)
        .arg(std::process::id().to_string())
        .spawn()
        .map(|_| ())
        .map_err(|error| {
            let _ = fs::rename(program, new_path(program));
            let _ = fs::rename(old_path(program), program);
            format!("The new version could not start: {error}")
        })
}

fn new_path(program: &Path) -> PathBuf {
    program.with_extension("new.exe")
}

fn old_path(program: &Path) -> PathBuf {
    program.with_extension("old.exe")
}

struct Sha256(BCRYPT_HASH_HANDLE);

impl Sha256 {
    fn new() -> Result<Self, String> {
        let mut hash = BCRYPT_HASH_HANDLE::default();
        let algorithm: BCRYPT_ALG_HANDLE = BCRYPT_SHA256_ALG_HANDLE;
        unsafe { BCryptCreateHash(algorithm, &mut hash, None, None, 0) }
            .ok()
            .map_err(|error| format!("SHA-256 is not available: {error}"))?;
        Ok(Self(hash))
    }

    fn add(&mut self, data: &[u8]) -> Result<(), String> {
        unsafe { BCryptHashData(self.0, data, 0) }
            .ok()
            .map_err(|error| format!("Could not compute the SHA-256: {error}"))
    }

    fn finish(self) -> Result<String, String> {
        let mut value = [0_u8; 32];
        unsafe { BCryptFinishHash(self.0, &mut value, 0) }
            .ok()
            .map_err(|error| format!("Could not compute the SHA-256: {error}"))?;
        Ok(value.iter().map(|byte| format!("{byte:02x}")).collect())
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        let _ = unsafe { BCryptDestroyHash(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_server::serve;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn release(tag: &str, file: &str, digest: &str) -> Vec<u8> {
        format!(
            r#"{{"tag_name":"{tag}","name":"x","assets":[
                {{"name":"clipzy-{tag}.zip","browser_download_url":"zip","size":1,"digest":null}},
                {{"name":"{file}","browser_download_url":"exe","size":3,"digest":{digest}}}]}}"#
        )
        .into_bytes()
    }

    #[test]
    fn only_a_newer_version_is_offered() {
        let digest = format!("\"sha256:{ABC_SHA256}\"");
        let found = |tag, current| {
            newer_release(&release(tag, "clipzy.exe", &digest), current)
                .unwrap()
                .map(|update| update.version)
        };
        assert_eq!(found("v0.1.29", "0.1.28").as_deref(), Some("0.1.29"));
        assert_eq!(found("0.1.100", "0.1.99").as_deref(), Some("0.1.100"));
        assert_eq!(found("v1.0.0", "0.1.28").as_deref(), Some("1.0.0"));
        assert_eq!(found("v0.1.28", "0.1.28"), None);
        assert_eq!(found("v0.1.9", "0.1.28"), None);
    }

    #[test]
    fn a_release_that_cannot_be_installed_is_not_offered() {
        let digest = format!("\"sha256:{ABC_SHA256}\"");
        for answer in [
            release("next", "clipzy.exe", &digest),
            release("v0.1.29.1", "clipzy.exe", &digest),
            release("v0.1.29", "other.exe", &digest),
            release("v0.1.29", "clipzy.exe", "null"),
            b"{}".to_vec(),
        ] {
            assert!(newer_release(&answer, "0.1.28").is_err());
        }
    }

    #[test]
    fn news_are_shown_in_the_language_of_windows() {
        let description = "Hello.\r\n\r\n- **New** `F9` key.\r\n- Less memory.\r\n\r\n\
            **New here?** Download it.\r\n\r\n---\r\n\r\n- Tecla nueva.\r\n";
        assert_eq!(news(description, false), "•  New F9 key.\n•  Less memory.");
        assert_eq!(news(description, true), "•  Tecla nueva.");
        assert_eq!(news("- Only English.", true), "•  Only English.");
        assert_eq!(news("No list", true), "");
        assert_eq!(news("", false), "");
    }

    #[test]
    fn a_damaged_download_leaves_the_program_as_it_was() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("clipzy.exe");
        fs::write(&program, "old").unwrap();
        let update = |url| Update {
            version: "0.1.29".to_owned(),
            description: String::new(),
            url,
            size: 3,
            sha256: ABC_SHA256.to_owned(),
        };
        let files = || fs::read_dir(folder.path()).unwrap().count();

        let answers = [
            (200, "abd"),
            (200, "ab"),
            (200, "abcd"),
            (404, "abc"),
            (200, "abc"),
        ];
        let url = serve(answers.map(|(status, body)| (status, body.into())).to_vec());
        for _ in 0..4 {
            assert!(install(&program, &update(url.clone()), |_| {}).is_err());
            assert_eq!(fs::read(&program).unwrap(), b"old");
            assert_eq!(files(), 1);
        }

        let mut percent = 0;
        install(&program, &update(url), |value| percent = value).unwrap();
        assert_eq!(percent, 100);
        assert_eq!(fs::read(&program).unwrap(), b"abc");
        assert_eq!(fs::read(old_path(&program)).unwrap(), b"old");
        assert_eq!(files(), 2);
    }
}
