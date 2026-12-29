<div align="center">
  <img src="assets/GigaRelay.png" width="104" alt="">
  <h1>GigaRelay</h1>
  <p>Drop folders or one ZIP. Get a GigaFile download link.</p>
  <p><strong>v1.0.1</strong> · Windows x64 · Portable · <a href="LICENSE">GPL-3.0-only</a></p>
  <p><a href="https://github.com/SnowySteki/GigaRelay-Portable/releases/download/v1.0.1/GigaRelay-v1.0.1-windows-x64-portable.zip"><strong>Download the portable ZIP</strong></a> · <a href="https://github.com/SnowySteki/GigaRelay-Portable/releases/tag/v1.0.1">Release notes and checksum</a></p>
  <img src="assets/window.png" width="510" alt="GigaRelay’s dark Windows interface with a folder drop area, archive name and save location">
</div>

## Download and run

1. Download **GigaRelay-v1.0.1-windows-x64-portable.zip** from [Releases](https://github.com/SnowySteki/GigaRelay-Portable/releases/latest). GitHub’s **Source code** archives contain the code only.
2. Choose **Extract All** and use a new folder. Keep the supporting files beside the app.
3. Double-click **GigaRelay.exe**. The Windows App Runtime and Visual C++ libraries are included. There is no installer.

The app is unsigned, so Windows SmartScreen may show a warning. Check the download source and compare the SHA-256 hash with the release before opening it. In PowerShell, from the download folder, run

```powershell
Get-FileHash .\GigaRelay-v1.0.1-windows-x64-portable.zip -Algorithm SHA256
```

## Why I built it

I wanted to share several folders as one link without switching between a ZIP tool, a browser and a list of folder names. GigaRelay puts those steps in one window.

## Features

- **Combine folders.** Drop up to 128 folders, edit the ZIP name and choose where to save it. Press **Enter** in the ZIP name field or click **Zip and upload**. Replacing an existing archive requires confirmation.
- **Reuse a ZIP.** Drop one existing ZIP to send it unchanged. If an upload fails after compression, retry without packing the folders again.
- **Share the link.** GigaRelay checks the uploaded size and copies the link followed by the top-level folder names. Use **Copy again** to restore the clipboard text.

GigaRelay requests 100 days of storage. Keep a backup. The size check does not verify individual files. The current limits are 500 GB, 100,000 files when creating an archive and 200,000 entries in an existing ZIP.

**Before uploading**, check the contents, including hidden files. The ZIP goes to [GigaFile](https://gigafile.jp/). Anyone with the link may be able to download it. Review the clipboard text for private names before sharing. Cancel cannot recall data already sent.

## Platforms and feedback

This release is for Windows x64. Other platforms are untested. Future work will focus on reliability and compatibility. [Report a problem or suggest a feature](https://github.com/SnowySteki/GigaRelay-Portable/issues) with your Windows version and steps to reproduce it. Leave out private paths, files and download links.

<details>
<summary><strong>Build from source on Windows x64</strong></summary>

Install [Rust stable for x64 MSVC](https://rustup.rs/), [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with Desktop development with C++ and the Windows SDK, and [PowerShell 7](https://learn.microsoft.com/powershell/scripting/install/installing-powershell-on-windows). Use a current Windows SDK with MakePri. From the project folder run

```powershell
.\portable.ps1
```

The script downloads pinned Microsoft packages from NuGet, merges WinUI resources and builds the self-contained folder under `target\ship`. Open the EXE in the folder printed at the end. See [Microsoft’s self-contained deployment guide](https://learn.microsoft.com/windows/apps/package-and-deploy/self-contained-deploy/deploy-self-contained-apps).

</details>

## Transparency, credits and license

This is a personal, vibe-coded project built with OpenAI Codex (GPT-6). The project owner supplied the logo as a Figma export. The interface uses Windows system icons. GigaRelay is independent of GigaFile and Microsoft.

Built with Rust, WinUI 3, [naui-winui3](https://docs.rs/naui-winui3/), [reqwest](https://docs.rs/reqwest/) and [zip](https://docs.rs/zip/).

© 2026 SnowySteki. GigaRelay is free software under the [GNU General Public License, version 3 only](LICENSE), with an [additional permission for Microsoft runtimes](EXCEPTION.md). It comes without warranty. Microsoft and other third-party components retain their own terms. See the **Licenses** folder in the portable ZIP.
