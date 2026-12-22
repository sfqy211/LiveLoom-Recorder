# Only the build host accesses the network. Stage verified files beside the executable.
param([Parameter(Mandatory)][string]$Destination)
$ErrorActionPreference = 'Stop'
$cache = Join-Path $PSScriptRoot '..\..\target\audio-downloads'
New-Item -ItemType Directory -Force -Path $cache | Out-Null

function Get-AudioArchive([string]$Name,[string]$Url,[string]$Sha256) {
    $file = Join-Path $cache $Name
    if (!(Test-Path $file) -or (Get-FileHash $file).Hash -ne $Sha256) {
        & curl.exe -fLsS --retry 3 --max-time 600 -o "$file.partial" $Url
        if ($LASTEXITCODE -or (Get-FileHash "$file.partial").Hash -ne $Sha256) {
            throw "Download or checksum failed for $Name"
        }
        Move-Item -Force -LiteralPath "$file.partial" -Destination $file
    }
    return $file
}

function Expand-AudioModel([string]$Key,[string]$Group,[string]$Name,[string]$Hash) {
    $file = Get-AudioArchive "recorder-$Key.tar.bz2" "https://github.com/k2-fsa/sherpa-onnx/releases/download/$Group/$Name.tar.bz2" $Hash
    $target = Join-Path $Destination "models\$Key"
    New-Item -ItemType Directory -Force -Path $target | Out-Null
    $files = @('model.int8.onnx','class_labels_indices.csv')
    if ($Key -eq 'zh') { $files = @('model.int8.onnx','tokens.txt','bbpe.model') }
    $paths = $files | ForEach-Object { "$Name/$_" }
    $strip = if ($Key -eq 'zh') { 2 } else { 1 }
    & tar.exe -xf $file -C $target --strip-components $strip @paths
    if ($LASTEXITCODE) { throw "Extract failed for $Key" }
    foreach ($item in $files) {
        if (!(Test-Path (Join-Path $target $item))) { throw "Missing model file $item" }
    }
    if ($Key -eq 'zh') {
        Set-Content -Encoding Ascii -Path (Join-Path $target 'model.meta.json') -Value '{"kind":"ctc"}'
    } else {
        $stream = [IO.File]::OpenRead((Join-Path $PSScriptRoot "..\audio\$Key-forest.json.gz"))
        $gzip = [IO.Compression.GZipStream]::new($stream,[IO.Compression.CompressionMode]::Decompress)
        $out = [IO.File]::Create((Join-Path $target 'forest.json'))
        try { $gzip.CopyTo($out) } finally { $gzip.Dispose(); $out.Dispose() }
    }
}

$manifest = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot '..\audio\models.json') | ConvertFrom-Json
foreach ($model in $manifest) {
    Expand-AudioModel $model.key $model.group $model.name $model.sha256
}

$ffmpeg = Get-AudioArchive 'recorder-ffmpeg.zip' 'https://github.com/GyanD/codexffmpeg/releases/download/7.0.2/ffmpeg-7.0.2-essentials_build.zip' 'd5308d30872b2739cf53169df61faba8639d39a19b20b91e611c177ef676f64c'
$bin = Join-Path $Destination 'ffmpeg'
New-Item -ItemType Directory -Force -Path $bin | Out-Null
& tar.exe -xf $ffmpeg -C $bin --strip-components 1 ffmpeg-7.0.2-essentials_build/bin/ffmpeg.exe ffmpeg-7.0.2-essentials_build/LICENSE ffmpeg-7.0.2-essentials_build/README.txt
if ($LASTEXITCODE) { throw 'FFmpeg extraction failed' }
Copy-Item "$PSScriptRoot\..\audio\Apache-2.0.txt","$PSScriptRoot\..\audio\Audio-Notice.txt" -Destination $Destination
