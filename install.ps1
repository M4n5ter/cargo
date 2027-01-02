# Install M4n5ter/cargo + Forge for x64 Windows. Pass -CargoOnly to skip Forge.
#   & ([scriptblock]::Create((irm https://github.com/M4n5ter/cargo/releases/latest/download/install.ps1)))
[CmdletBinding()]
param(
    [string]$Version = 'latest',
    [string]$InstallDir = $(if ($env:CARGO_HOME) { Join-Path $env:CARGO_HOME 'bin' } else { Join-Path $HOME '.cargo\bin' }),
    [switch]$CargoOnly,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
if ($env:OS -ne 'Windows_NT') { throw 'This installer requires Windows. Use install.sh on macOS or Linux.' }
$InstallDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDir)
$target = Join-Path $InstallDir 'cargo.exe'
$backup = Join-Path $InstallDir 'cargo.rustup.exe'
# Reads the file instead of running it: older builds recurse when run as rustup.
function Test-ForkCargo([string]$Path) {
    [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($Path)) -match '(huacnlee|M4n5ter)/cargo'
}
# Earlier versions of this script overwrote rustup.exe with this cargo, which
# breaks rustup and every proxy. Puts the real one back.
function Restore-Rustup {
    $rustup = Join-Path $InstallDir 'rustup.exe'
    if (-not (Test-Path -LiteralPath $rustup) -or -not (Test-ForkCargo $rustup)) { return }
    $real = @($backup, $target) | Where-Object { (Test-Path -LiteralPath $_) -and -not (Test-ForkCargo $_) } | Select-Object -First 1
    if ($real) {
        Copy-Item -LiteralPath $real -Destination "$rustup.staged"
        Move-Item -LiteralPath "$rustup.staged" -Destination $rustup -Force
        Write-Host "Restored $rustup from $real"
    } else {
        Write-Warning "$rustup is a copy of this cargo and no original is left; reinstall rustup from https://rustup.rs."
    }
}

function Install-CargoExecutable([string]$Source, [string]$Destination, [string]$Previous) {
    $item = Get-Item -LiteralPath $Destination -Force -ErrorAction SilentlyContinue
    if (-not $item) {
        [IO.File]::Move($Source, $Destination)
        return
    }
    if (-not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        [IO.File]::Replace($Source, $Destination, $Previous)
        return
    }

    # ReplaceFileW rejects symlink destinations. Rename the rustup proxy itself
    # without ever opening rustup.exe for writing. PS 5.1 returns Target as an array.
    $links = @($item.Target)
    $dir = $item.DirectoryName
    $rustupPath = Join-Path $dir 'rustup.exe'
    if ($item.LinkType -ne 'SymbolicLink' -or $links.Count -ne 1 -or
        [IO.Path]::GetFullPath([IO.Path]::Combine($dir, $links[0])) -ine $rustupPath -or
        -not (Test-Path -LiteralPath $rustupPath -PathType Leaf)) {
        throw "Unexpected Cargo link at $Destination. Leaving it untouched."
    }

    if ($PSVersionTable.PSVersion.Major -ge 7) {
        [IO.File]::Move($Source, $Destination, $true)
    } else {
        # .NET Framework lacks the overwrite overload. Restore the link on failure.
        [IO.File]::Move($Destination, $Previous)
        try {
            [IO.File]::Move($Source, $Destination)
        } catch {
            [IO.File]::Move($Previous, $Destination)
            throw
        }
    }
}

function Remove-Pair([string]$Path) {
    # Windows PowerShell 5.1 can follow junctions during recursive removal.
    $lib = Join-Path $Path 'lib'
    if (Test-Path -LiteralPath $lib) {
        [IO.Directory]::Delete($lib)
    }
    Remove-Item -LiteralPath $Path -Recurse -Force
}

function New-ForgePair([string]$Stage, [string]$Cargo) {
    $toolchain = '1.101.0'
    $forgeVersion = '0.3.0'
    $root = Join-Path $Stage '.cargo-forge'
    $bin = Join-Path $root 'bin'
    $forge = Join-Path $root 'forge'
    $null = New-Item -ItemType Directory -Path $bin,$forge
    Copy-Item -LiteralPath $Cargo -Destination "$bin\cargo.exe"

    $manifest = Join-Path $pair 'forge\manifest.json'
    if ($managed -and (Test-Path -LiteralPath $manifest) -and
        [version]((Get-Content -LiteralPath $manifest -Raw | ConvertFrom-Json).version.TrimStart('v')) -ge [version]$forgeVersion) {
        foreach ($item in 'bin','backend','manifest.json','LICENSE-APACHE','LICENSE-MIT','README.md') {
            Copy-Item -LiteralPath "$pair\forge\$item" -Destination $forge -Recurse -Force
        }
    } else {
        $archive = Join-Path $Stage 'forge.tar.gz'
        $url = "https://github.com/0xtlt/forge/releases/download/v$forgeVersion/forge-v$forgeVersion-$triple.tar.gz"
        Write-Host "Downloading Forge v$forgeVersion for $triple..."
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive
        if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine '3bb2cedaa376d4e7dc5ddaf18bcce19fee4857116dd26e8ece3187c8da981367') {
            throw 'Forge checksum verification failed.'
        }
        & tar.exe -xzf $archive -C $forge
        if ($LASTEXITCODE) { throw 'Could not unpack Forge.' }
    }

    # Do not let rustup's automatic self-update replace the cargo.exe launcher.
    & rustup.exe toolchain install $toolchain --profile minimal --component llvm-tools,rustfmt,clippy --no-self-update --no-update
    if ($LASTEXITCODE) { throw "Could not install Rust $toolchain." }
    $rustc = & rustup.exe which --toolchain $toolchain rustc
    if ($LASTEXITCODE) { throw "Could not find rustc $toolchain." }
    $tools = Split-Path -Parent $rustc
    # Forge puts rustc's directory first on PATH. Nested Cargo calls need the fork.
    Get-ChildItem -LiteralPath $tools -File | Where-Object { $_.Name -in 'rustc.exe','rustdoc.exe' -or $_.Extension -eq '.dll' } | ForEach-Object {
        if ($_.PSDrive.Root -eq [IO.Path]::GetPathRoot($bin)) {
            $null = New-Item -ItemType HardLink -Path (Join-Path $bin $_.Name) -Target $_.FullName
        } else {
            Copy-Item -LiteralPath $_.FullName -Destination $bin
        }
    }
    $null = New-Item -ItemType Junction -Path "$root\lib" -Target (Join-Path (Split-Path -Parent $tools) 'lib')
    $source = Join-Path $Stage 'launcher.rs'
    @'
use std::{env, io, process::{Command, exit}};

fn main() -> io::Result<()> {
    let exe = env::current_exe()?;
    let root = exe.parent().unwrap().join(".cargo-forge");
    let cargo = root.join("bin/cargo.exe");
    let forge = root.join("forge");
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mut cmd = match args.first().and_then(|a| a.to_str()) {
        Some("build" | "b" | "check" | "c" | "run" | "r" | "test" | "t" | "bench" | "rustc") => {
            let mut keys = env::var_os("CARGO_BUILD_CACHE_KEY_ENV").unwrap_or_default();
            if !keys.is_empty() { keys.push(" "); }
            keys.push("__FORGE_CONFIG_ID");
            let mut c = Command::new(forge.join("bin/forge.exe"));
            c.env("FORGE_HOME", &forge)
                .env("FORGE_CARGO", cargo)
                .env("FORGE_RUSTC", root.join("bin/rustc.exe"))
                .env("RUSTUP_TOOLCHAIN", "RUST_VERSION")
                .env("FORGE_EXPERIMENTAL_WINDOWS", "1")
                .env("CARGO_BUILD_CACHE_KEY_ENV", keys)
                .arg("--no-store");
            c
        }
        _ => Command::new(cargo),
    };
    exit(cmd.args(args).status()?.code().unwrap_or(1))
}
'@.Replace('RUST_VERSION', $toolchain) | Set-Content -LiteralPath $source -Encoding ASCII
    & $rustc --edition=2021 $source -o "$Stage\cargo.exe"
    if ($LASTEXITCODE) { throw 'Could not build the launcher. Check the MSVC build tools and Windows SDK.' }
    (Get-FileHash -LiteralPath "$Stage\cargo.exe").Hash | Set-Content -LiteralPath "$root\launcher.sha256" -Encoding ASCII

    $probe = Join-Path $Stage 'test'
    $null = New-Item -ItemType Directory -Path "$probe\src"
    @'
[package]
name = "cf"
version = "0.1.0"
edition = "2024"
[workspace]
'@ | Set-Content -LiteralPath "$probe\Cargo.toml" -Encoding ASCII
    'fn main() { println!("ok"); }' | Set-Content -LiteralPath "$probe\src\main.rs" -Encoding ASCII
    $homeBefore = $env:CARGO_HOME
    $fallbackBefore = $env:FORGE_NO_LLVM_FALLBACK
    Push-Location -LiteralPath $probe
    try {
        $env:CARGO_HOME = "$probe\home"
        $env:FORGE_NO_LLVM_FALLBACK = '1'
        # Release avoids long incremental paths that PowerShell 5.1 cannot remove.
        $output = & "$Stage\cargo.exe" run --release --offline --quiet
        if ($LASTEXITCODE -or $output -ne 'ok') { throw 'Forge native Windows probe failed. Use -CargoOnly to install Cargo alone.' }
    } finally {
        Pop-Location
        $env:CARGO_HOME = $homeBefore
        $env:FORGE_NO_LLVM_FALLBACK = $fallbackBefore
    }
}

$pair = Join-Path $InstallDir '.cargo-forge'
$marker = Join-Path $pair 'launcher.sha256'
$managed = Test-Path -LiteralPath $marker -PathType Leaf
if ($managed -and (Test-Path -LiteralPath $target) -and
    (Get-FileHash -LiteralPath $target).Hash -ne (Get-Content -LiteralPath $marker)) {
    throw "Cargo changed after installation. Leaving $target and $pair untouched."
}
if (-not $managed -and -not $CargoOnly -and -not $Uninstall -and (Test-Path -LiteralPath $pair)) {
    throw "Conflicting files at $pair. Leaving them untouched."
}
if ($Uninstall) {
    if (Test-Path -LiteralPath $backup) {
        if (Test-ForkCargo $backup) { throw "$backup is a forked cargo; reinstall rustup from https://rustup.rs." }
        Restore-Rustup
        Move-Item -LiteralPath $backup -Destination $target -Force
        Write-Host "Restored $target"
    } elseif ($managed) {
        Remove-Item -LiteralPath $target
    } else {
        throw "Nothing to restore: $backup does not exist."
    }
    if ($managed) { Remove-Pair $pair }
    return
}
$architecture = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
$triple = switch ($architecture) {
    'AMD64' { 'x86_64-pc-windows-msvc' }
    default { throw "Unsupported CPU architecture: $architecture (Windows releases support x86_64 only)." }
}
$repo = 'M4n5ter/cargo'
if ($Version -eq 'latest') {
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$repo/releases/latest"
    $Version = $release.tag_name
}
$Version = $Version -replace '^v', ''
if ($Version -notmatch '^\d+\.\d+\.\d+([.-][A-Za-z0-9.-]+)?$') { throw 'Version must be a release version such as 0.102.0-1 or v0.102.0-1.' }
$asset = "cargo-$Version-$triple.zip"
$base = "https://github.com/$repo/releases/download/v$Version"
$work = Join-Path ([IO.Path]::GetTempPath()) ('cargo-install-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    Write-Host "Downloading cargo $Version for $triple..."
    $archive = Join-Path $work $asset
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $archive
    $checksums = Join-Path $work 'SHA256SUMS'
    Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $checksums
    $expected = @(Get-Content $checksums | ForEach-Object {
        if ($_ -match '^([a-fA-F0-9]{64})\s+\*?(.+)$' -and $Matches[2] -ceq $asset) { $Matches[1] }
    })
    if ($expected.Count -ne 1) { throw "Missing or ambiguous checksum for $asset" }
    if ((Get-FileHash $archive -Algorithm SHA256).Hash -ine $expected[0]) { throw 'Checksum verification failed; nothing was installed.' }
    $unpacked = Join-Path $work 'unpacked'
    Expand-Archive -LiteralPath $archive -DestinationPath $unpacked
    $binary = Join-Path $unpacked 'cargo.exe'
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) { throw 'Release archive is missing cargo.exe.' }
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Restore-Rustup
    $stage = Join-Path $InstallDir ('.cargo-install-' + [Guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $stage
    $candidate = Join-Path $stage '.cargo-forge'
    $previous = Join-Path $stage 'previous'
    try {
        if ($CargoOnly) {
            Copy-Item -LiteralPath $binary -Destination "$stage\cargo.exe"
        } else {
            Write-Host 'Enabling the experimental Forge x64 Windows backend for Cargo builds.'
            New-ForgePair $stage $binary
        }
        if ((Test-Path -LiteralPath $backup) -and (Test-ForkCargo $backup)) {
            Remove-Item -LiteralPath $backup -Force
        }
        if (-not $managed -and (Test-Path -LiteralPath $target) -and -not (Test-Path -LiteralPath $backup)) {
            if (-not (Test-ForkCargo $target)) {
                Copy-Item -LiteralPath $target -Destination $backup
            } elseif (Test-Path -LiteralPath "$InstallDir\rustup.exe") {
                Copy-Item -LiteralPath "$InstallDir\rustup.exe" -Destination $backup
            }
        }
        # Keep the old pair until the new executable is in place.
        if ($managed) { [IO.Directory]::Move($pair, $previous) }
        try {
            if (-not $CargoOnly) { [IO.Directory]::Move($candidate, $pair) }
            Install-CargoExecutable "$stage\cargo.exe" $target "$stage\replaced.exe"
        } catch {
            if (-not $CargoOnly -and -not (Test-Path -LiteralPath $candidate)) {
                [IO.Directory]::Move($pair, $candidate)
            }
            if ($managed) { [IO.Directory]::Move($previous, $pair) }
            throw
        }
        if ($managed) { Remove-Pair $previous }
    } finally {
        if (Test-Path -LiteralPath $candidate) { Remove-Pair $candidate }
        if (-not (Test-Path -LiteralPath $previous)) { Remove-Item -LiteralPath $stage -Recurse -Force }
    }
    Write-Host "Installed $target"
    if (Test-Path -LiteralPath $backup) { Write-Host "Previous cargo kept as $backup (restore with -Uninstall)." }
    # Nightly builds use Cranelift for local crates; it ships as a component.
    # rustup logs to stderr, which Windows PowerShell turns into errors. Under
    # `Stop` the first log line would abort the script.
    $ErrorActionPreference = 'Continue'
    $rustupCommand = Get-Command rustup -ErrorAction SilentlyContinue
    if ($CargoOnly -and $rustupCommand -and -not (Test-ForkCargo $rustupCommand.Source) -and (rustup toolchain list | Select-String '^nightly')) {
        Write-Host 'Adding the Cranelift backend to the nightly toolchain...'
        rustup component add rustc-codegen-cranelift-preview --toolchain nightly *> $null
        if ($LASTEXITCODE -ne 0) { Write-Host 'Cranelift is not available for this nightly; nightly builds use LLVM.' }
    }
    if (-not $CargoOnly) { Write-Host 'Rerun this installer to update Cargo + Forge. Use -CargoOnly to switch to standalone Cargo.' }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
