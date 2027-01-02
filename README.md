<p align="center"><img src="assets/tibro.svg" width="84" alt=""></p>
<h1 align="center">Tibro</h1>
<p align="center"><strong>Your tracks. Your mix.</strong></p>
<p align="center">
  <a href="https://github.com/Just69Glitch/Tibro/releases/latest"><strong>Download for Windows</strong></a> ·
  <a href="#get-started">Get started</a> ·
  <a href="#roadmap">Roadmap</a> ·
  <a href="https://github.com/Just69Glitch/Tibro/releases">Release notes</a>
</p>

![Tibro player preview with a train crossing a mountain valley at sunset](assets/every-track.png)

Tibro plays local video files. If your recording has separate tracks for game audio, voice chat and your microphone, you can balance all three while you watch. For a film in another language, put the original dialogue and translation on screen together.

## Playback

<table>
<tr><th width="50%">Mix individual tracks</th><th width="50%">Preview before you seek</th></tr>
<tr>
<td><img src="assets/mix.gif" alt="The dialogue level rises while music and ambience are lowered independently."></td>
<td><img src="assets/seek.gif" alt="The timeline preview moves between chapters and shows the frame and time at the pointer."></td>
</tr>
<tr>
<td>Listen to one track, several or all of them. Mute a track or adjust the master volume without losing your mix.</td>
<td>Scan thumbnails, jump between chapters and add bookmarks to moments you want to revisit.</td>
</tr>
</table>

### Read two languages at once

![English and Arabic captions with timing, size and colour controls for the selected subtitle track](assets/subtitles.png)

Show up to four text subtitle layers. Adjust each layer’s timing, position, font and colours independently. Import a subtitle file or search online. When plain text overlaps, Tibro makes room around tracks you’ve positioned. To set a track’s position, choose **Adjust** and change **Distance from the edge**.

### Keep the playlist in reach

![Tibro with a docked playlist and the selected recording highlighted](assets/playlist.png)

Dock the playlist beside the video or detach it into its own window. Change playback speed from **0.1× to 2×** while keeping audio, video and subtitles together. Choose a light or dark theme, customize shortcuts and switch between English and Arabic.

*The illustrations and animations above come from the Tibro trailer. The five screenshots below show the packaged v0.1.1 player.*

<details>
<summary>View five player screenshots at 1920 × 1080</summary>

Select any screenshot to open it at full size.

**Playback**

[![Tibro playing a railway scene with English and Arabic subtitles positioned separately above the timeline](assets/player.png)](assets/player.png)

**Audio mixer**

[![The audio mixer with a separate volume slider for each of four tracks](assets/player-mixer.png)](assets/player-mixer.png)

**Subtitles**

[![The subtitle panel with English and Arabic tracks](assets/player-subtitles.png)](assets/player-subtitles.png)

**Chapters and marks**

[![Chapter names and timestamps listed above the playback controls](assets/player-chapters.png)](assets/player-chapters.png)

**Playback speed**

[![The speed menu with nine playback rates from 0.1× to 2×](assets/player-speed.png)](assets/player-speed.png)

</details>

## Get started

Choose a download from [Releases](https://github.com/Just69Glitch/Tibro/releases). Run Tibro-Setup.exe for a per-user installation with a Start menu shortcut. For portable use, download Tibro.zip, extract the entire folder to a location you can write to and open `tibro.exe`. Windows may warn you about an unsigned executable. The portable build has been tested on 64-bit Windows 11.

To check the download, run `Get-FileHash .\Tibro.zip -Algorithm SHA256` in PowerShell and compare the result with `SHA256SUMS.txt` from the same release. This checks file integrity. It does not verify the publisher.

Press **Space** to pause, **F** for full screen and **B** to mark a moment. Use the arrow keys to seek and **M** to mute.

Tibro plays local files. HDR video is converted for standard displays. Picture-based subtitles and disc menus are not supported.

## Roadmap

These are the areas we want to explore after the first release. The list has no fixed order or delivery dates. See [release notes](https://github.com/Just69Glitch/Tibro/releases) for what has shipped.

| Area | What we want to add |
| --- | --- |
| Subtitles | Picture-based subtitles, including PGS from Blu-ray and VobSub from DVD. |
| Bookmarks and loops | Import and export bookmarks, and repeat a section between two marks. |
| Picture quality | Improve frame delivery at high frame rates. Add native HDR output on compatible displays and explore Dolby Vision. |
| Sound | Explore Dolby Atmos and DTS:X playback beyond the standard surround mix. |
| Media formats | Camera RAW, AU, CAF and W64 files, plus unprotected DVD, Blu-ray and ISO playback. |
| Network playback | Open online video sources after updating the privacy policy and network controls. |
| Themes | Preview and select themes in Settings, adjust transparency and corner rounding, and share themes as files. |
| Plug-ins | Explore optional local integrations that can control playback and respond to player events. |
| Screen recording | Capture the screen from Tibro. The recording workflow is still open for design. |
| Platforms | Bring Tibro to macOS and Linux after polishing the Windows experience. |

## Updates and data

Official builds check for updates while Tibro is open and ask before installation. Settings → About lets you choose the interval, switch to manual checks or opt into beta versions. You can also switch to manual checks from an update offer. Your settings and playback history stay in `%LOCALAPPDATA%\Tibro`. Read the [privacy policy](PRIVACY.md) and [terms](TERMS.md).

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
