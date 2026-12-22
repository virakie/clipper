# Clipper guide

## Portable Windows x64

Download **Clipper-x.y.z-win64-portable.zip** from [Releases](https://github.com/virakie/clipper/releases/latest). Extract the entire Clipper folder to a writable location and run **clipper.exe**. FFmpeg and FFprobe are included. No installer or PATH changes are needed.

Recording starts on the main display by default. Press **Shift+F3** to save the last two minutes, or **Ctrl+Alt+C** to show or hide the panel. Use the tray menu to quit. Settings and logs are stored beside the executable. Choose your video destination in **Save folder**.

The smaller **Clipper-x.y.z-win64.zip** is for updating existing installations that already have FFmpeg and FFprobe. Exit Clipper before replacing files. Keep your clipper.ini.

## Recording settings

Open **Change Shortcuts** to reassign either global hotkey.

**Recording encoder** defaults to NVIDIA H.264. NVIDIA HEVC, AMD H.264, Intel Quick Sync H.264 and CPU H.264 are selectable. Clipper checks a new selection with synthetic frames before switching. If the check fails, the previous setting stays active. Changing encoders restarts the replay buffer, so save any footage you want to keep first. CPU encoding can compete with a game for processor time. HEVC needs a compatible player.

While Game mode is capturing a game, open **Game profile** and turn on separate settings for its executable. Then set resolution, frame rate and clip length in the main menu. Clipper remembers these values by executable name. Other games and monitors keep the global settings. Turning the profile off removes its overrides. The recording encoder and audio settings are global.

## Replay memory and saves

The replay keeps up to the selected duration. Set `video_mib = 1024` in `clipper.ini` next to the executable and restart to change the video budget (64 to 16384 MiB, default 1024). High-motion scenes can shorten the replay when it reaches this limit. Audio, frames still referenced by pending saves and FFmpeg use additional memory.

If the capture changed within the clip length (a game opened or closed), one press saves two files: the part before the change and the part after it.

Press the save hotkey again during a save to queue a second replay at that moment. A third request while both slots are busy gives an error. Normal exit waits for accepted replays. Video streams directly to FFmpeg. Audio uses temporary PCM storage.

Trim exports replace the selected destination only after encoding succeeds and the result fits the requested size. If the limit is too small, shorten the selection or raise the target.

## Trimming

Open the scissors panel and drop a clip. Drag the playhead or selection edges for a reduced-resolution preview. Nearby forward samples reuse the decoder, and reverse scrubbing uses a cache of up to 48 frames or 12 MiB. Release for a full preview at the chosen position.

Click the codec button beside the MB target to choose an encoder. **AV1** and **H.264** use the CPU. **NV 264** and **NV AV1** use NVIDIA NVENC and require a compatible GPU and FFmpeg build. Click **Export** to apply the size limit. If hardware encoding fails, select a CPU option and retry.

Choose **Instant copy** in the same menu to save without re-encoding. This bypasses the size limit and may include video before the selection because it starts on a keyframe. Use regular export for precise cuts.

### Timeline controls

The timeline shows audio peaks from the first audio track. The waveform loads in the background. Silent files and clips with no audio remain usable.

| Shortcut | Action |
| --- | --- |
| Space / P | Play or pause / play the selection |
| I / O | Set the start / end at the playhead |
| Left / Right | Move one frame at the nominal frame rate |
| Shift + Left / Right | Move one second |
| Ctrl + Left / Right | Jump to the selection start / end |
| Home / End | Jump to the start / end of the clip |
| Esc | Cancel an active export while the trimmer has focus |

During an export, the Export button becomes Cancel. Cancelling before finalization keeps any existing destination file intact.

## Recording diagnostics

Open **Recording diagnostics** in the main menu for a snapshot of frame delivery, buffered time, video memory, audio levels and queued saves. Delivery measures encoded frames arriving over the last two seconds, including repeated frames. Open the menu again to refresh.

Enable **Notify when a clip is saved** for Windows notifications. Success notices default to off. Failed saves request a notification even when success notices are off.

## Regression tests

Run `.\scripts\test-media.ps1` in PowerShell with FFmpeg and ffprobe on PATH. Add `-Nvenc` on an NVIDIA GPU with AV1 encoding to include both hardware encoders and instant copy. The script generates and removes its own sample.
