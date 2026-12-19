# Build and package the separate-install edition using the MSVC toolchain.
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$utf8 = [System.Text.UTF8Encoding]::new($false)
$originalEncoding = [Console]::OutputEncoding
$target = 'x86_64-pc-windows-msvc'
Push-Location (Join-Path $PSScriptRoot '..')
try {
    [Console]::OutputEncoding = $utf8
    Get-Command cargo-about -ErrorAction Stop | Out-Null
    cargo build --release --locked --target $target
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed.' }

    $metadataJson = cargo metadata --locked --filter-platform $target --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed.' }
    $metadata = ConvertFrom-Json -InputObject ($metadataJson -join "`n")
    $package = $metadata.packages | Where-Object id -EQ $metadata.resolve.root
    $name = "WavFrame-$($package.version)-windows-x64-ffmpeg-separate"
    $dist = New-Item -ItemType Directory -Path 'dist' -Force
    $stage = New-Item -ItemType Directory -Path (Join-Path $dist.FullName ([guid]::NewGuid()))
    try {
        $exe = Join-Path $metadata.target_directory "$target/release/wavframe.exe"
        Copy-Item -LiteralPath $exe -Destination (Join-Path $stage.FullName 'WavFrame.exe')
        Copy-Item -LiteralPath 'README.md','LICENSE','THIRD_PARTY_NOTICES.txt' -Destination $stage
        $testDocs = New-Item -ItemType Directory -Path (Join-Path $stage.FullName 'tests')
        Copy-Item -LiteralPath 'tests/ACCEPTANCE.md' -Destination $testDocs
        cargo about generate --locked --fail --target $target `
            -o (Join-Path $stage.FullName 'RUST_DEPENDENCY_LICENSES.txt') 'scripts/about.hbs'
        if ($LASTEXITCODE -ne 0) { throw 'Could not generate the dependency licenses.' }

        $fonts = $metadata.packages | Where-Object name -EQ 'epaint_default_fonts'
        $fontSource = Join-Path (Split-Path $fonts.manifest_path) 'fonts'
        $fontDest = New-Item -ItemType Directory -Path (Join-Path $stage.FullName 'FONT_LICENSES')
        foreach ($file in 'Hack-Regular.txt','OFL.txt','UFL.txt','emoji-icon-font-mit-license.txt') {
            Copy-Item -LiteralPath (Join-Path $fontSource $file) -Destination $fontDest
        }

        $khronos = $metadata.packages | Where-Object name -EQ 'khronos_api'
        $registry = Split-Path $khronos.manifest_path
        $notices = foreach ($file in 'api/xml/gl.xml','api/xml/wgl.xml','api_egl/api/egl.xml') {
            $source = [IO.File]::ReadAllText((Join-Path $registry $file))
            $header = [regex]::Match($source, '(?s)<registry>\s*(?:<comment>|<!--)(.*?)(?:</comment>|-->)')
            if (!$header.Success) { throw "Missing Khronos registry notice: $file" }
            "khronos_api $($khronos.version): $file`n$($header.Groups[1].Value.Trim())"
        }
        [IO.File]::WriteAllText((Join-Path $stage.FullName 'KHRONOS_REGISTRY_NOTICES.txt'), ($notices -join "`n`n"), $utf8)

        $sysroot = rustc --target $target --print sysroot
        if ($LASTEXITCODE -ne 0) { throw 'Could not locate the Rust toolchain.' }
        $rustDocs = Join-Path $sysroot 'share/doc/rust'
        $toolchainLicenses = Join-Path $rustDocs 'licenses'
        if (!(Test-Path -LiteralPath $toolchainLicenses -PathType Container)) {
            throw 'Install rust-docs for the active toolchain and run this script again.'
        }
        $toolchainDest = New-Item -ItemType Directory -Path (Join-Path $stage.FullName 'RUST_TOOLCHAIN_LICENSES')
        Copy-Item -LiteralPath $toolchainLicenses -Recurse -Destination $toolchainDest
        Copy-Item -LiteralPath (Join-Path $rustDocs 'COPYRIGHT-library.html') -Destination $toolchainDest
        Copy-Item -LiteralPath (Join-Path $rustDocs 'COPYRIGHT.html') -Destination $toolchainDest

        $zip = Join-Path $dist.FullName "$name.zip"
        if (Test-Path -LiteralPath $zip) { throw "Archive already exists: $zip" }
        Compress-Archive -Path (Join-Path $stage.FullName '*') -DestinationPath $zip
        Write-Output $zip
    }
    finally {
        Remove-Item -LiteralPath $stage.FullName -Recurse -Force
    }
}
finally {
    Pop-Location
    [Console]::OutputEncoding = $originalEncoding
}
