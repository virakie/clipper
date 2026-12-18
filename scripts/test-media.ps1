# Exercise the real encoders without reading personal recordings.
param([switch]$Nvenc)
$ErrorActionPreference = 'Stop'
$previousSample = $env:CLIPPER_TRIM_SAMPLE
$sample = Join-Path ([IO.Path]::GetTempPath()) ("clipper-" + [guid]::NewGuid() + ".mp4")
Push-Location (Join-Path $PSScriptRoot '..')
try {
    ffmpeg -nostdin -v error -f lavfi -i testsrc2=size=640x360:rate=30 -f lavfi -i sine=frequency=440 -t 61 -c:v libx264 -g 30 -bf 0 -preset ultrafast -c:a aac $sample
    if ($LASTEXITCODE) { throw "Could not create test media" }
    $env:CLIPPER_TRIM_SAMPLE = $sample
    $options = @('--include-ignored')
    if (!$Nvenc) { $options += @('--skip', 'real_nvenc_and_copy') }
    cargo test --locked -- @options
    if ($LASTEXITCODE) { throw "Media tests failed" }
} finally {
    $env:CLIPPER_TRIM_SAMPLE = $previousSample
    Remove-Item -LiteralPath $sample -ErrorAction SilentlyContinue
    Pop-Location
}
