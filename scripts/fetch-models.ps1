# 下载并校验模型到 .\models。-TestWavs <目录> 同时解出测试音频（CI 用）。
param([string]$TestWavs)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$base = 'https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models'
# 固定用 2024-07-17 版：2025-09-09 版是粤语微调，普通话和英文明显变差
$name = 'sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17'
$root = Split-Path -Parent $PSScriptRoot
$models = Join-Path $root 'models'
$tmp = Join-Path ([IO.Path]::GetTempPath()) "capslockvoice-$PID"
New-Item -ItemType Directory -Force $models, $tmp | Out-Null

function Get-Verified($file, $sha256) {
    $out = Join-Path $tmp $file
    Invoke-WebRequest "$base/$file" -OutFile $out -UseBasicParsing
    if ((Get-FileHash $out -Algorithm SHA256).Hash -ne $sha256) { throw "$file 校验失败" }
    return $out
}

try {
    $archive = Get-Verified "$name.tar.bz2" '7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e'
    $vad = Get-Verified 'silero_vad.onnx' '9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6'
    & "$env:SystemRoot\System32\tar.exe" -xf $archive -C $tmp
    if ($LASTEXITCODE -ne 0) { throw '解压失败' }
    $src = Join-Path $tmp $name
    Copy-Item (Join-Path $src 'model.int8.onnx'), (Join-Path $src 'tokens.txt'), $vad $models
    Copy-Item (Join-Path $src 'LICENSE') (Join-Path $models 'SenseVoice-LICENSE.txt')
    if ($TestWavs) {
        New-Item -ItemType Directory -Force $TestWavs | Out-Null
        Copy-Item (Join-Path $src 'test_wavs\*.wav') $TestWavs
    }
}
finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
