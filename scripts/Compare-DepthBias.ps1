param(
    [string]$TargetDir = 'target/native',
    [ValidateRange(1,10)][int]$Pairs = 3
)
$ErrorActionPreference='Stop'
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
$previous = [Environment]::GetEnvironmentVariable('WGR_VK_DYNAMIC_BIAS','Process')
try {
    $exe = Get-ChildItem (Join-Path $TargetDir 'release/deps') -Filter 'depth_bias_reference-*.exe' | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (!$exe) { throw 'Compile primeiro o teste depth_bias_reference em release.' }
    $rows = @()
    for ($i=0;$i -lt $Pairs;$i++) {
        $order = if ($i % 2 -eq 0) { @('0','1') } else { @('1','0') }
        foreach ($mode in $order) {
            $env:WGR_VK_DYNAMIC_BIAS=$mode
            $lines = @(& $exe.FullName --ignored --nocapture)
            if ($LASTEXITCODE -ne 0) { throw "Fixture GPU reprovada em modo $mode" }
            $line = $lines | Where-Object { $_ -match '^depth_bias_reference adapter=' } | Select-Object -First 1
            if ($line -notmatch 'count=(\d+) create_ms=([0-9.]+) physical_created=(\d+) reused=(\d+) live=(\d+) depth_hash=([0-9a-f]+) distinct=(\d+)') { throw 'Telemetria da fixture ausente.' }
            $rows += [pscustomobject]@{mode=[int]$mode;pair=$i;count=[int]$Matches[1];create_ms=[double]::Parse($Matches[2],[Globalization.CultureInfo]::InvariantCulture);physical_created=[int]$Matches[3];reused=[int]$Matches[4];live=[int]$Matches[5];depth_hash=$Matches[6];distinct=[int]$Matches[7]}
        }
    }
    if (@($rows.depth_hash|Sort-Object -Unique).Count -ne 1) { throw 'Divergencia de profundidade entre controle e candidato.' }
    $a = ($rows|Where-Object mode -eq 0|Measure-Object create_ms -Average).Average
    $b = ($rows|Where-Object mode -eq 1|Measure-Object create_ms -Average).Average
    $report=[pscustomobject]@{fixture_sha256=(Get-FileHash $exe.FullName).Hash; control_mean_ms=$a;candidate_mean_ms=$b;speedup=$a/$b;depth_hash=$rows[0].depth_hash;measurements=$rows}
    New-Item -ItemType Directory -Force artifacts|Out-Null
    $path=Join-Path artifacts ('depth-bias-ab-'+(Get-Date -Format 'yyyyMMdd-HHmmss')+'.json')
    $report|ConvertTo-Json -Depth 5|Set-Content -Encoding UTF8 $path
    $report|ConvertTo-Json -Depth 5
} finally {
    [Environment]::SetEnvironmentVariable('WGR_VK_DYNAMIC_BIAS',$previous,'Process')
    Pop-Location
}
