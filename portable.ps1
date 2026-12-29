# Run in PowerShell 7 with Visual Studio C++ Build Tools and Rust (x64 MSVC).
$ErrorActionPreference = 'Stop'
if ($pwd.Path -ne $PSScriptRoot) { throw 'Run from the GigaRelay project folder.' }
$dir = [IO.Directory]::CreateDirectory("$pwd\target\ship").FullName
# Only ship a fresh folder, never reuse the contents of a previous release.
$out = [IO.Directory]::CreateDirectory("$dir\$([guid]::NewGuid())\GigaRelay").FullName
$licenses = [IO.Directory]::CreateDirectory("$out\Licenses").FullName
$version = '2.7.2'
$packages = @{
    foundation = 'A9ADC6A1B868AA3FF4B726A27998F2C6D40DE025CA3AA5F695D7D93B04062B38'
    interactiveexperiences = '0C13E1AA123401481AE230B313D40304084002256013925AEE96C89F372744B5'
    winui = '59EDA5A550A80C0613D4AD8529B51241FBBBCEC20DA8A029FD9931E71F2B6435'
    runtime = '635593BFB285050F72806E50FE2D0D29A2A4371BC89348C446DF49DDE91AD4A2'
}

# Follow the native file list and class registrations in the SDK's
# Microsoft.WindowsAppSDK.SelfContained.targets. No WebView, push or app restart.
[xml]$manifest = Get-Content app.manifest -Raw
foreach ($component in $packages.Keys | Sort-Object) {
    $id = "microsoft.windowsappsdk.$component"
    $path = "$dir\$id.$version.nupkg"
    if (!(Test-Path $path)) {
        Invoke-WebRequest "https://api.nuget.org/v3-flatcontainer/$id/$version/$id.$version.nupkg" -OutFile $path
    }
    if ((Get-FileHash $path).Hash -ne $packages[$component]) { throw "Unexpected contents of $id" }
    $zip = [IO.Compression.ZipFile]::OpenRead($path)
    try {
        foreach ($entry in $zip.Entries) {
            $name = $entry.FullName
            if ($name -match '^runtimes-framework/win-x64/native/(.+\.(dll|pri|mui|png|xbf|xaml))$') {
                $dest = "$out\$($Matches[1])"
            } elseif ($name -match '^metadata/(10\.0\.18362\.0/)?[^/]+\.winmd$') {
                $dest = "$out\$($entry.Name)"
            } elseif ($name -match '^(license|notice)\.txt$') {
                $dest = "$licenses\$id-$name"
            } else { continue }
            [void][IO.Directory]::CreateDirectory((Split-Path $dest))
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dest)
        }
        $fragment = $zip.GetEntry('runtimes-framework/package.appxfragment')
        if (!$fragment) { continue }
        $reader = [IO.StreamReader]::new($fragment.Open())
        try { [xml]$xml = $reader.ReadToEnd() } finally { $reader.Dispose() }
        foreach ($server in $xml.SelectNodes("//*[local-name()='InProcessServer']")) {
            if ($server.Path -eq 'Microsoft.Web.WebView2.Core.dll') { continue }
            if (!(Test-Path "$out\$($server.Path)")) { throw "Missing $($server.Path)" }
            $file = $manifest.CreateElement('file','urn:schemas-microsoft-com:asm.v3')
            $file.SetAttribute('name', $server.Path)
            foreach ($class in $server.ActivatableClass) {
                $item = $manifest.CreateElement('activatableClass','urn:schemas-microsoft-com:winrt.v1')
                $item.SetAttribute('name', $class.ActivatableClassId)
                $item.SetAttribute('threadingModel','both')
                [void]$file.AppendChild($item)
            }
            [void]$manifest.DocumentElement.AppendChild($file)
        }
    } finally { $zip.Dispose() }
}
$manifest.Save("$dir\portable.manifest")

# Unpackaged XAML looks for a single resource index beside the executable.
$makepri = Get-ChildItem (Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Windows Kits\10\bin\*\x64\makepri.exe') |
    Sort-Object FullName -Descending | Select-Object -First 1
if (!$makepri) { throw 'Install the Windows SDK with MakePri.exe.' }
(Get-ChildItem $out -Filter 'Microsoft.*.pri').FullName | Set-Content "$dir\pri.resfiles" -Encoding utf8
@'
<resources targetOsVersion="10.0.0" majorVersion="1">
  <index root="\" startIndexAt="pri.resfiles">
    <default>
      <qualifier name="Language" value="en-US" />
      <qualifier name="Scale" value="100" />
      <qualifier name="Contrast" value="standard" />
    </default>
    <indexer-config type="PRI" />
    <indexer-config type="RESFILES" qualifierDelimiter="." />
  </index>
</resources>
'@ | Set-Content "$dir\priconfig.xml"
& $makepri.FullName new /pr $dir /cf "$dir\priconfig.xml" /of "$out\GigaRelay.pri" /in GigaRelay /o | Out-Null
if ($LASTEXITCODE) { throw 'Failed to merge WinUI resources.' }

# Use the deployment copies of the VC++ libraries from the installed toolchain.
$vswhere = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
$crt = & $vswhere -latest -products '*' -find 'VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\vcruntime140.dll' |
    Sort-Object -Descending | Select-Object -First 1
if (!$crt) { throw 'Missing x64 Visual C++ redistributable libraries.' }
Copy-Item "$(Split-Path $crt)\*.dll" $out

# Keep developer paths out of Rust diagnostics and the PE debug record.
$oldFlags = $env:CARGO_ENCODED_RUSTFLAGS
try {
    $env:CARGO_ENCODED_RUSTFLAGS = @(
        "--remap-path-prefix=$env:USERPROFILE=/build/home"
        "--remap-path-prefix=$pwd=/build/app"
        '-C'
        'link-arg=/PDBALTPATH:%_PDB%'
    ) -join [char]31
    cargo build --release --locked --features portable
    if ($LASTEXITCODE) { throw 'Portable build failed.' }
    Copy-Item target\release\gigarelay.exe "$out\GigaRelay.exe"
} finally { $env:CARGO_ENCODED_RUSTFLAGS = $oldFlags }

# Include upstream notices, including additional licenses in dual-licensed crates.
$metadata = cargo metadata --format-version 1 --locked --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json
if ($LASTEXITCODE) { throw 'Could not read dependency licenses.' }
$notices = foreach ($p in $metadata.packages) {
    if (!$p.source) { continue }
    $files = Get-ChildItem (Split-Path $p.manifest_path) -File |
        Where-Object Name -Match '^(license|licence|copying|notice|copyright|unlicense)'
    if (!$files) { throw "Missing license for $($p.name)" }
    "===== $($p.name) $($p.version) ($($p.license)) ====="
    foreach ($file in $files) { $file.Name; Get-Content $file.FullName -Raw }
}
$notices | Set-Content "$licenses\Rust-dependencies.txt" -Encoding utf8

# Keep the license and matching source link with every portable build.
$appVersion = ($metadata.packages | Where-Object name -EQ 'gigarelay').version
Copy-Item -LiteralPath 'LICENSE', 'EXCEPTION.md' -Destination $out
@"
GigaRelay $appVersion | Windows x64 | Portable
Copyright 2026 SnowySteki

Extract the entire ZIP to a new folder and open GigaRelay.exe.
Keep all files and subfolders together. No installer is required.

Drop folders to create and upload one ZIP, or drop one ZIP to send it unchanged.
Check the contents first. Anyone with the link may be able to download your
files. The clipboard can include folder names. Keep a separate backup.
Cancel cannot recall data already sent to GigaFile.

GigaRelay is free software under GNU GPL version 3 only, without warranty.
See LICENSE and EXCEPTION.md for the terms and Microsoft runtime permission.
Source code and build instructions for this release:
https://github.com/SnowySteki/GigaRelay-Portable/tree/v$appVersion

Microsoft components are separately licensed. Review the terms in Licenses
and use those components only if you agree to their terms. That folder also
contains third-party notices. GigaRelay is independent of GigaFile and Microsoft.
"@ | Set-Content "$out\Read me.txt" -Encoding utf8
Write-Host "Portable folder ready at $out"
