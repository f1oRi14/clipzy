# How clipzy works

```text
screen ─► capture ─► encoder ─► replay buffer ─┐
                                               ├─► MP4
PC audio, microphone ─► audio buffers ─────────┘
```

The video is encoded all the time, but nothing is written to the clips folder until
the hotkey is pressed. Saving copies the encoded video into an MP4. It is not
encoded again, so it takes a moment and does not lose quality.

## Where things are

| | |
|---|---|
| `apps/clipzy/src/main.rs` | Startup, tray and shutdown |
| `runtime.rs`, `settings.rs` | What the window controls |
| `capture.rs`, `capture/` | Screen images, their timing and recovery |
| `screen_duplication.rs` | Capture for Windows 10 |
| `gpu_scaler.rs`, `gpu_scaler/`, `nv12_shader.rs` | Size and color conversion |
| `mft_encoder.rs`, `mft_encoder/` | H.264 encoders |
| `audio_capture.rs` | PC audio and microphone |
| `audio_devices.rs` | The list of audio devices and the chosen ones |
| `replay_save.rs`, `clip_folder.rs`, `remux.rs`, `mp4_edit_list.rs` | From the hotkey to the file |
| `monitors.rs` | The connected monitors and which one is recorded |
| `notification.rs`, `notification/` | The notification of a saved clip, and its sound |
| `updates.rs`, `http.rs` | Looking for a new version and installing it |
| `report.rs` | The report of a problem, taken from the log |
| `ui/` | The window: its parts, its cards and `app.slint`, which joins them |
| `crates/clipzy-core` | Settings and buffers, without Windows |
| `vendor/windows-capture` | Modified copy; see its `CLIPZY_PATCHES.md` |

## Things that are easy to break

- **Capture.** Windows 11 uses Windows Graphics Capture. Windows 10 cannot hide the
  border that it draws, so there clipzy uses Desktop Duplication, with two devices
  that share a texture. Merging them stalls capture when the graphics card is busy.
  `FIX YELLOW BORDER` uses it on Windows 11 too: some versions draw the border again
  when a game fills the screen, although they allowed clipzy to hide it.
- **Encoder.** The first choice reads surfaces directly from the graphics card. If
  it fails, clipzy sends images through system memory, and last it uses the software
  encoder.
- **Surfaces.** A pool surface returns only when its output came out and the encoder
  released the image. AMD encoders keep images after their output.
- **Still screens.** Windows sends no images when nothing moves. clipzy repeats the
  last one, or the video would never reach the moment of the hotkey.
- **Audio devices.** A source records the chosen device while it is connected, and
  the Windows default otherwise. The first device it records becomes the chosen one,
  so a new default never replaces it. Changing it must not restart capture.
- **Time.** Video, audio and hotkey use the same Windows clock (QPC).
- **Priority.** While an encoder on the graphics card works, the process runs just
  above normal: its driver has threads of its own that lose images if they wait. The
  software encoder does heavy work and must not do this.
- **Memory.** Up to 256 MB of video stay in RAM and older video goes to `%TEMP%`. If
  that disk is full, the oldest video is dropped.
- **Restarts.** After an error or a change of monitor, capture starts again and
  continues the same timeline. A clip covers up to 10 seconds of interruption with
  the last image. If the size or the encoder changed, each part is a clip of its own,
  because one MP4 cannot mix them. Sleep, choosing another monitor and changes of the
  capture settings empty the replay. A change of resolution restarts only Desktop
  Duplication, and only for a larger size: it never counts as a failure.

## Publishing a version

Change the version in `Cargo.toml`, push it to `main` and then push its tag:

```powershell
git tag v1.0.0
git push origin v1.0.0
```

GitHub Actions tests that commit, builds it and leaves a draft with `clipzy.exe` and the
ZIP. Nobody sees it yet. Try those files, and then publish them:

```powershell
gh release edit v1.0.0 --notes-file notes.md --draft=false --latest
```

`release.yml` can also be started by hand: it does the same without creating the draft.

clipzy shows the lines of the notes that start with `- `. Write them in English and,
after a `---` line, in Spanish. Keep them few and short: five lines are visible.

The ZIP is for new users. Older versions install the `clipzy.exe` next to it, so a
release without that file is not offered. Its SHA-256 comes from GitHub. Drafts and
pre-releases are not offered either.

## Variables for testing

| | |
|---|---|
| `CLIPZY_CAPTURE_METHOD` | `wgc` or `duplication` |
| `CLIPZY_GPU_SURFACE=0` | Sends images through system memory |
| `WINDOWS_CAPTURE_FORCE_WARP=1` | Works as if there were no graphics card |
