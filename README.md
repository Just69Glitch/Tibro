<p align="center"><img src="assets/tibro.svg" width="96" alt=""></p>
<h1 align="center">Tibro</h1>

Tibro is a Windows media player for recordings with multiple soundtracks and subtitles. Balance game audio, voice chat and your microphone separately, or follow a film in two languages at once.

![Tibro with chapters and playback controls](assets/player.png)

## Get started

Choose a download from [Releases](https://github.com/Just69Glitch/Tibro/releases). Run Tibro-Setup.exe for a per-user installation with a Start menu shortcut. For portable use, download Tibro.zip, extract the entire folder to a location you can write to and open `tibro.exe`. Windows may warn you about an unsigned executable. The portable build has been tested on 64-bit Windows 11.

To check the download, run `Get-FileHash .\Tibro.zip -Algorithm SHA256` in PowerShell and compare the result with `SHA256SUMS.txt` from the same release. This checks file integrity. It does not verify the publisher.

## Playback

- Choose one, several or all soundtracks. Adjust each track independently and use the master volume for the full mix.
- Display up to four text subtitle layers, each with its own timing, position, colours and font. Open your own subtitles or search online.
- Change speed from 0.1× to 2× across the whole recording.
- Find a moment with timeline previews, chapter markers and custom bookmarks.
- Detach the playlist, switch between light and dark themes and customize shortcuts in English or Arabic.

Press **Space** to pause, **F** for full screen and **B** to mark a moment. Use the arrow keys to seek and **M** to mute.

Tibro plays local files. HDR video is converted for standard displays. Picture-based subtitles and disc menus are not supported.

## Updates and data

The official portable build checks for updates and asks before installation. Settings → About lets you check manually, turn checks off or opt into beta versions. Your settings and playback history stay in `%LOCALAPPDATA%\Tibro`. Read the [privacy policy](PRIVACY.md) and [terms](TERMS.md).

## Build the player

Use 64-bit Windows, the Rust 1.99.1 MSVC toolchain, Visual Studio 2022 C++ tools and the GStreamer 1.28.9 MSVC x64 runtime and development files with libass. In PowerShell, point the first line at the SDK folder containing bin and lib.

```powershell
$sdk = 'C:\gstreamer\1.0\msvc_x86_64'
$env:PATH = "$sdk\bin;$env:PATH"
$env:PKG_CONFIG_LIBDIR = "$sdk\lib\pkgconfig;$sdk\share\pkgconfig"
cargo build --locked --release --target x86_64-pc-windows-msvc -p tibro --features native-player
.\target\x86_64-pc-windows-msvc\release\tibro.exe
```

Local builds use the SDK at runtime. They leave official in-app updates disabled so that an update cannot replace your custom build.

## License

Tibro is available under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE) and [third-party packages](THIRD-PARTY.md).
