# SPDX-License-Identifier: GPL-3.0-or-later
# Run in the native x64 build environment. Image creation uses the cross builder.
param(
    [Parameter(Mandatory)][string]$Images,
    [Parameter(Mandatory)][string]$Destination,
    [Parameter(Mandatory)][string]$TargetDirectory,
    [string]$DesktopLibrary,
    [switch]$NetworkStats
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$imagesToCopy = @(Get-ChildItem -LiteralPath $Images -File -Filter 'session-*-*.ram')
if (!$imagesToCopy.Count) { throw 'No Session images found' }
foreach ($image in $imagesToCopy) {
    if ($image.Name -cnotmatch '^session-[1-9][0-9]*-[1-9][0-9]*\.ram$') { throw 'Invalid Session image name' }
}
New-Item -ItemType Directory -Force $Destination | Out-Null
$monitor = Join-Path $Destination 'trames-monitor.exe'
$source = Join-Path $root 'tests\abi\guest\whpx.c'
$object = Join-Path $TargetDirectory 'session-whpx.obj'
$devices = @()
if ($DesktopLibrary) {
    $library = (Resolve-Path -LiteralPath $DesktopLibrary).Path
    $devices = @('/DSESSION_GPU', '/DSESSION_DESKTOP')
} else {
    $library = Join-Path $TargetDirectory 'release\examples\session_disk.lib'
    cargo.exe build --manifest-path "$root\Cargo.toml" --target-dir $TargetDirectory --release --locked -p trames-vfs --example session_disk
    if ($LASTEXITCODE) { throw 'Session disk provider build failed' }
}
# Test builds can report queue counters and reduce the negotiated width.
if ($NetworkStats) { $devices += '/DSESSION_NET_STATS' }
cl.exe @devices /MD /DSESSION_DISK /DSESSION_PRODUCT /DSESSION_STREAM /DSESSION_CONSOLE /nologo /W4 /WX /O2 "/Fo$object" $source $library `
    winmm.lib WinHvPlatform.lib d3d11.lib d3dcompiler.lib dxgi.lib dxguid.lib Advapi32.lib bcrypt.lib ntdll.lib ws2_32.lib userenv.lib kernel32.lib user32.lib gdi32.lib `
    shell32.lib ole32.lib oleaut32.lib uuid.lib crypt32.lib secur32.lib iphlpapi.lib dnsapi.lib powrprof.lib `
    propsys.lib synchronization.lib /link /OPT:REF "/OUT:$monitor"
if ($LASTEXITCODE) { throw 'WHPX Session monitor build failed' }
foreach ($image in $imagesToCopy) {
    Copy-Item -LiteralPath $image.FullName -Destination $Destination -Force
}
