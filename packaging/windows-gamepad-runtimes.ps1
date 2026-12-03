# Run from a Visual Studio developer shell before cargo xtask package.
[CmdletBinding()]
param(
    [string]$PlatformToolset = 'v143',
    [string]$Destination = (Join-Path $PSScriptRoot '../app/assets/native/gamepad')
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-VerifiedArchive([string]$Url, [string]$Digest, [string]$Archive) {
    Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $Archive
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $Archive).Hash -ine $Digest) {
        throw "SHA256 verification failed for $Url"
    }
}

function Assert-X64Dll([string]$Path) {
    $file = [IO.File]::OpenRead($Path)
    try {
        $reader = [IO.BinaryReader]::new($file)
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Invalid PE: $Path" }
        $file.Position = 0x3c
        $file.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Expected an x64 PE: $Path"
        }
        $file.Position += 16
        if (($reader.ReadUInt16() -band 0x2000) -eq 0) { throw "Expected a DLL: $Path" }
    } finally {
        $file.Dispose()
    }
}

$msbuild = Get-Command MSBuild.exe -ErrorAction Stop
$root = Join-Path ([IO.Path]::GetTempPath()) ("fockytv-gamepad-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $root | Out-Null
try {
    $sdl = Join-Path $root 'sdl.zip'
    $vigem = Join-Path $root 'vigem.zip'
    $commit = '9e91a124d179bf26a878a952153042ac871da243'
    $sdlUrl = 'https://github.com/libsdl-org/SDL/releases/download/release-2.32.10/SDL2-2.32.10-win32-x64.zip'
    Get-VerifiedArchive $sdlUrl '6cf9706eefd0a4a06dc764007934d428afaf029fabdd408a9e646048c91e18fb' $sdl
    Get-VerifiedArchive "https://codeload.github.com/nefarius/ViGEmClient/zip/$commit" '42768a8172e494ff82f622c33ae7566133540937263026240bf2593750a5da68' $vigem
    $sdlDir = Join-Path $root 'sdl'
    Expand-Archive -LiteralPath $sdl -DestinationPath $sdlDir
    Expand-Archive -LiteralPath $vigem -DestinationPath $root
    $source = Join-Path $root "ViGEmClient-$commit"
    $output = Join-Path $root 'out'
    $buildArgs = @('/nologo', '/t:Build', '/p:Configuration=Release_DLL', '/p:Platform=x64', "/p:PlatformToolset=$PlatformToolset", "/p:OutDir=$output/")
    # CL appends _CL_ to the upstream command line, so /MT replaces /MD.
    $originalCompilerSuffix = $env:_CL_
    try {
        $env:_CL_ = '/MT'
        & $msbuild.Source (Join-Path $source 'ViGEmClient.sln') @buildArgs
        if ($LASTEXITCODE -ne 0) { throw "ViGEmClient build failed with exit code $LASTEXITCODE" }
    } finally {
        $env:_CL_ = $originalCompilerSuffix
    }

    $sdlDll = Join-Path $sdlDir 'SDL2.dll'
    $vigemDll = Join-Path $output 'ViGEmClient.dll'
    Assert-X64Dll $sdlDll
    Assert-X64Dll $vigemDll
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    Copy-Item -LiteralPath $sdlDll, $vigemDll -Destination $Destination
    Copy-Item -LiteralPath (Join-Path $sdlDir 'README-SDL.txt') -Destination $Destination
    Copy-Item -LiteralPath (Join-Path $source 'LICENSE') -Destination (Join-Path $Destination 'LICENSE-ViGEmClient.txt')
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
