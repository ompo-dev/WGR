param(
    [string]$Executable = (Join-Path $PSScriptRoot '../WGR.exe'),
    [ValidateSet('0','30','60')][string]$Fps = '0',
    [ValidateSet('gta5','env_test')][string]$Map = 'gta5',
    [switch]$GpuLogs,
    [switch]$Stress,
    [ValidateSet('Standard','Large','None')][string]$StressProfile = 'Standard',
    [switch]$CameraAnchor,
    [switch]$IsolatedInput,
    [switch]$Tuned,
    [ValidateSet('Default','Priority')][string]$Warmup = 'Default',
    [ValidateRange(128,65536)][int]$WarmPipelineLimit = 8192,
    [switch]$ResourceCounters,
    [ValidateRange(0,1000)][double]$MinimumFps = 0,
    [ValidateRange(0,1048576)][int]$MinAvailableRamMiB = 0,
    [ValidateRange(0,1048576)][int]$MinCommitHeadroomMiB = 0,
    [string]$Name = 'uncapped'
)
$ErrorActionPreference = 'Stop'
$project = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$exe = (Resolve-Path -LiteralPath $Executable).Path
if ($Name -notmatch '^[a-zA-Z0-9_-]{1,40}$') { throw 'Nome de medição inválido.' }
if (Get-Process WGR -ErrorAction SilentlyContinue) { throw 'Feche a instância WGR existente antes de medir uma única engine.' }
$reportPath = Join-Path $project "artifacts/perf-$Name.json"
if (Test-Path -LiteralPath $reportPath) { throw 'Use um nome novo para preservar a medição anterior.' }
$before = (Get-PSDrive C).Free
$launcherHash=(Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
$adjacentRuntime=Join-Path (Split-Path $exe -Parent) 'wgr-rage.exe'
$runtimeHash=if(Test-Path -LiteralPath $adjacentRuntime){(Get-FileHash -LiteralPath $adjacentRuntime -Algorithm SHA256).Hash}else{$null}
$hostBefore=Get-CimInstance Win32_PerfFormattedData_PerfOS_Memory | Select-Object AvailableMBytes,CommittedBytes,CommitLimit,PagesInputPersec
$commitHeadroomMiB=[math]::Floor(([double]$hostBefore.CommitLimit-[double]$hostBefore.CommittedBytes)/1MB)
if ($hostBefore.AvailableMBytes -lt $MinAvailableRamMiB -or $commitHeadroomMiB -lt $MinCommitHeadroomMiB) {
    throw ('Memória insuficiente para comparação controlada: disponível {0} MiB (mínimo {1}), margem de commit {2} MiB (mínimo {3}). Nenhum aplicativo foi encerrado.' -f $hostBefore.AvailableMBytes,$MinAvailableRamMiB,$commitHeadroomMiB,$MinCommitHeadroomMiB)
}
$samples = [Collections.Generic.List[object]]::new()
$arguments = @('--gta-smoke','--gta-fps',$Fps,'--smoke',('"'+$reportPath+'"'))
if ($Map -eq 'env_test') { $arguments += @('--gta-map','env_test') }
if ($GpuLogs) { $arguments += '--gta-logs' }
# This is the interactive product under test, not a background helper. An
# occluded/hidden window changes browser timers and invalidates presentation tests.
$benchmarkStarted = Get-Date
if ($Stress -and $StressProfile -eq 'None') { throw 'Use -StressProfile Standard ou Large com -Stress.' }
if ($Map -ne 'gta5') {
    if ($Stress -or $StressProfile -eq 'Large') { throw 'O teste de caças exige GTA V.' }
    $StressProfile = 'None'
}
$isStress = $StressProfile -ne 'None'
$worldDuration = switch ($StressProfile) { 'Standard' {40} 'Large' {70} default {30} }
$requiredVehicles = switch ($StressProfile) { 'Standard' {18} 'Large' {54} default {0} }
$requiredBursts = 2*$requiredVehicles
$requiredScenario = if($CameraAnchor){4}else{2}
$overrides = @{}
$overrides['WGR_STRESS_CAMERA_ANCHOR'] = if($CameraAnchor){'1'}else{'0'}
$overrides['WGR_BENCHMARK_ISOLATE_INPUT'] = if($IsolatedInput){'1'}else{'0'}
if($IsolatedInput){$overrides['WGR_INPUT_INJECT']=$null;$overrides['WGR_TEST_LOOK_CONTROL']=$null;$overrides['WGR_MOUSE_CONTROL_LOOK']=$null}
$overrides['WGR_TEST_STRESS'] = switch ($StressProfile) { 'Standard' {'1'} 'Large' {'3'} default {'0'} }
if ($isStress) { $overrides['WGR_FRAME_PACING']='1' }
if ($Tuned) {
    $overrides['WGR_PARALLEL_FINISH']='1'
    $overrides['WGR_ENCODER_WORKERS']='6'
    $overrides['WGR_ENCODER_BATCH_PASSES']='16'
    $overrides['WGR_LOCAL_BIND_CACHE']='1'
    $overrides['WGR_LOCAL_BIND_EPOCHS']='0'
    $overrides['WGR_SHARED_UNIFORM_LAYOUTS']='1'
    $overrides['WGR_UNIFORM_CHUNK_MIB']='4'
    $overrides['WGR_SHADER_AWARE_WARMUP']='0'
    $overrides['WGR_HOT_PIPELINES']=$null
    $overrides['MUGUET_PERF_DIAGNOSTICS']=$null
}
if ($Warmup -eq 'Priority') {
    $overrides['WGR_HOT_PIPELINES']='priority'
    $overrides['WGR_WARM_PIPELINE_LIMIT']=[string]$WarmPipelineLimit
}
$savedEnv=@{}
$rendererConfig=[ordered]@{}
try {
    foreach($key in $overrides.Keys) {
        $savedEnv[$key]=[Environment]::GetEnvironmentVariable($key,'Process')
        [Environment]::SetEnvironmentVariable($key,$overrides[$key],'Process')
        $rendererConfig[$key]=[Environment]::GetEnvironmentVariable($key,'Process')
    }
    foreach($key in @('WGR_PARALLEL_FINISH','WGR_ENCODER_WORKERS','WGR_ENCODER_BATCH_PASSES','WGR_ENCODER_BATCH_DRAWS','WGR_ENCODER_MAX_BATCHES','WGR_LOCAL_BIND_CACHE','WGR_LOCAL_BIND_EPOCHS','WGR_SHARED_UNIFORM_LAYOUTS','WGR_UNIFORM_CHUNK_MIB','WGR_SHADER_AWARE_WARMUP','WGR_HOT_PIPELINES','MUGUET_PERF_DIAGNOSTICS','WGR_FRAME_PHASES','WGR_ASYNC_STATS','WGR_ASSET_HOT_CACHE_MIB','WGR_IO_WORKERS','WGR_GUEST_CORES','WGR_DISK_SINGLEFLIGHT','WGR_DISK_READERS','WGR_SHARED_CPU_STAGE','WGR_RING_STATS','WGR_UNIFORM_FRAME_SLOTS','WGR_EARLY_ENCODER_FINISH')) {
    $rendererConfig[$key]=[Environment]::GetEnvironmentVariable($key,'Process')
    }
    $rendererConfig['WGR_PRELINK_THREADS']=[Environment]::GetEnvironmentVariable('WGR_PRELINK_THREADS','Process')
    $rendererConfig['WGR_FAST_IMPORTS']=[Environment]::GetEnvironmentVariable('WGR_FAST_IMPORTS','Process')
    $rendererConfig['WGR_PHYSICS_SCRATCH_KIB']=[Environment]::GetEnvironmentVariable('WGR_PHYSICS_SCRATCH_KIB','Process')
    $rendererConfig['WGR_ADAPTIVE_WARMUP']=[Environment]::GetEnvironmentVariable('WGR_ADAPTIVE_WARMUP','Process')
    $rendererConfig['WGR_WARM_PIPELINE_LIMIT']=[Environment]::GetEnvironmentVariable('WGR_WARM_PIPELINE_LIMIT','Process')
    $rendererConfig['WGR_COMPLETION_POLL_US']=[Environment]::GetEnvironmentVariable('WGR_COMPLETION_POLL_US','Process')
    $rendererConfig['WGR_STRICT_DEMAND_PIPELINES']=[Environment]::GetEnvironmentVariable('WGR_STRICT_DEMAND_PIPELINES','Process')
    $rendererConfig['WGR_VK_DYNAMIC_BIAS']=[Environment]::GetEnvironmentVariable('WGR_VK_DYNAMIC_BIAS','Process')
    $rendererConfig['WGR_VK_COMPACT_WARMUP']=[Environment]::GetEnvironmentVariable('WGR_VK_COMPACT_WARMUP','Process')
    $rendererConfig['WGR_GPU_BACKEND']=[Environment]::GetEnvironmentVariable('WGR_GPU_BACKEND','Process')
    $rendererConfig['WGR_DRIVER_PIPELINE_CACHE']=[Environment]::GetEnvironmentVariable('WGR_DRIVER_PIPELINE_CACHE','Process')
    $rendererConfig['WGR_UNIFORM_BELT']=[Environment]::GetEnvironmentVariable('WGR_UNIFORM_BELT','Process')
    $rendererConfig['WGR_DRAW_SHARED_CAPACITY']=[Environment]::GetEnvironmentVariable('WGR_DRAW_SHARED_CAPACITY','Process')
    $rendererConfig['WGR_DAMAGE_POOL_CAPACITY']=[Environment]::GetEnvironmentVariable('WGR_DAMAGE_POOL_CAPACITY','Process')
    $rendererConfig['WGR_DRAW_DEPENDENCY_CAPACITY']=[Environment]::GetEnvironmentVariable('WGR_DRAW_DEPENDENCY_CAPACITY','Process')
    $process = Start-Process -FilePath $exe -ArgumentList $arguments -WindowStyle Normal -PassThru
} finally {
    foreach($key in $savedEnv.Keys) { [Environment]::SetEnvironmentVariable($key,$savedEnv[$key],'Process') }
}
$watch = [Diagnostics.Stopwatch]::StartNew()
$nativeIdentities=[Collections.Generic.HashSet[string]]::new()
$nativeMissingSamples=0; $nativeRestarted=$false; $nativeExitedEarly=$false
while (-not $process.HasExited -and $watch.Elapsed.TotalSeconds -lt 930) {
    $sampleStarted=$watch.Elapsed.TotalSeconds
    # Follow only this process tree; other applications also use WebView2.
    $rows = @(Get-CimInstance Win32_Process -Filter "name='msedgewebview2.exe' OR name='WGR.exe' OR name='wgr-rage.exe'")
    $ids = [Collections.Generic.HashSet[int]]::new(); [void]$ids.Add($process.Id)
    do {
        $added = $false
        foreach ($row in $rows) {
            if ($ids.Contains([int]$row.ParentProcessId) -and $ids.Add([int]$row.ProcessId)) { $added = $true }
        }
    } while ($added)
    $members = @(foreach ($idValue in $ids) {
        $item = Get-Process -Id $idValue -ErrorAction SilentlyContinue
        if ($item) {
            $native = $rows | Where-Object ProcessId -eq $idValue | Select-Object -First 1
            [pscustomobject]@{ pid=$item.Id; created=$native.CreationDate; name=$item.ProcessName; private_bytes=$item.PrivateMemorySize64; working_bytes=$item.WorkingSet64; cpu_seconds=$item.TotalProcessorTime.TotalSeconds; read_transfer_bytes=$native.ReadTransferCount; write_transfer_bytes=$native.WriteTransferCount }
        }
    })
    $gpu = @(Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUProcessMemory -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^pid_(\d+)_' -and $ids.Contains([int]$Matches[1]) } | ForEach-Object { [pscustomobject]@{instance=$_.Name;dedicated_bytes=[long]$_.DedicatedUsage;shared_bytes=[long]$_.SharedUsage;committed_bytes=[long]$_.TotalCommitted} })
    $memory = Get-CimInstance Win32_PerfFormattedData_PerfOS_Memory | Select-Object AvailableMBytes,CommittedBytes,CommitLimit,PagesInputPersec,PagesOutputPersec
    $engines=@(); $disk=$null
    if ($ResourceCounters) {
        $engines=@(Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^pid_(\d+)_(.+)$' -and $ids.Contains([int]$Matches[1]) } | ForEach-Object { [pscustomobject]@{instance=$_.Name;engine=($_.Name -replace '^pid_\d+_','');utilization_pct=[double]$_.UtilizationPercentage} })
        $disk=Get-CimInstance Win32_PerfFormattedData_PerfDisk_PhysicalDisk -Filter "Name='_Total'" -ErrorAction SilentlyContinue | Select-Object DiskReadBytesPersec,DiskWriteBytesPersec,DiskReadsPersec,DiskWritesPersec
    }
    $compilers=@(Get-Process cargo,rustc,link,cl,clang,clang-cl -ErrorAction SilentlyContinue | Where-Object {-not $ids.Contains($_.Id)} | Select-Object Id,ProcessName,CPU,WorkingSet64)
    $samples.Add([pscustomobject]@{ seconds=[math]::Round($watch.Elapsed.TotalSeconds,3); sample_duration_ms=[math]::Round(($watch.Elapsed.TotalSeconds-$sampleStarted)*1000,1); members=$members; private_bytes=($members|Measure-Object private_bytes -Sum).Sum; working_bytes=($members|Measure-Object working_bytes -Sum).Sum; gpu_process_memory=$gpu; gpu_engines=$engines; system_physical_disk=$disk; free_disk_bytes=(Get-PSDrive C).Free; system_memory=$memory; concurrent_compilers=$compilers; visible_main_window=($process.MainWindowHandle -ne [IntPtr]::Zero) })
    $nativeMembers=@($members | Where-Object name -eq 'wgr-rage')
    foreach($nativeMember in $nativeMembers) { [void]$nativeIdentities.Add("$($nativeMember.pid):$($nativeMember.created)") }
    if($nativeMembers.Count){$nativeMissingSamples=0}elseif($nativeIdentities.Count){$nativeMissingSamples++}
    if($isStress -and $nativeIdentities.Count -gt 1){$nativeRestarted=$true}
    if($isStress -and $nativeMissingSamples -ge 2 -and -not $process.HasExited){$nativeExitedEarly=$true}
    if($nativeRestarted -or $nativeExitedEarly){
        # Close only the launcher started by this benchmark. Preserve its
        # partial report and logs rather than accepting a restarted session.
        if(-not $process.HasExited){[void]$process.CloseMainWindow();[void]$process.WaitForExit(10000)}
        break
    }
    Start-Sleep -Seconds 5
    $process.Refresh()
}
# Avoid serializing the growing sample history repeatedly while the game
# is competing for CPU, RAM and disk bandwidth.
$samples | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $project "artifacts/perf-$Name-resources.json")
if (-not $process.HasExited) { [void]$process.CloseMainWindow(); throw 'Benchmark excedeu o prazo; fechamento solicitado somente à janela de teste.' }
$report = Get-Content -LiteralPath $reportPath -Raw | ConvertFrom-Json
$values = @($report.fps_samples | Where-Object { $_.at_ms -ge ($report.world_at_ms + 4000) } | ForEach-Object { [double]$_.fps } | Sort-Object)
if ($isStress) { $MinimumFps = [math]::Max(60,$MinimumFps) }
$vehicles = 0; $bursts = 0; $targeted = 0; $destroyed = 0; $stressFinished = $false; $peakExisting=0; $peakOnScreen=0; $fullLoadSamples=0
$targetHandles = [Collections.Generic.HashSet[int]]::new()
$visibleHoldMs=0; $cameraAnchorEvent=$null; $cameraObservations=@();$inputLast=$null
$frameIntervals = @()
$ioSamples=@()
$onePercentLow=$null
$damagePoolWarnings=$null; $deformationSkipped=$null; $fallenVehicles=$null
$activeFps=@(); $phaseFps=@{spawn=@();formation=@();detonation=@();wreckage=@()}; $phase='spawn'; $activeEndSeconds=$null; $scenarioVersion=$null; $physicsWarningFirst=$null; $physicsWarningLast=$null; $renderFirst=$null; $renderLast=$null; $peakLivePipelines=0
if ($isStress -and $report.diagnostic.game_id) {
    $logPath = Join-Path $env:LOCALAPPDATA ('WGR/profiles/'+$report.diagnostic.game_id+'/native-logs/output.log')
    if ((Test-Path -LiteralPath $logPath) -and (Get-Item -LiteralPath $logPath).LastWriteTime -ge $benchmarkStarted) {
        foreach ($line in (Get-Content -LiteralPath $logPath | Select-String 'native_stress_|"type":"game-fps"')) {
            if ($line.Line -match 'WGR_EVENT (\{.*\})') {
                $event = $Matches[1] | ConvertFrom-Json
                if($event.type -eq 'game-fps' -and $event.payload.render -and -not $stressFinished){
                    $peakLivePipelines=[math]::Max($peakLivePipelines,[long]$event.payload.render.live_pipelines)
                    if($event.payload.world_elapsed_ms -lt 4000 -or $null -eq $renderFirst){$renderFirst=$event.payload.render}
                    $renderLast=$event.payload.render
                }
                if ($event.type -eq 'native_stress_vehicle') { $vehicles = [math]::Max($vehicles,[int]$event.count) }
                if ($event.type -eq 'native_stress_burst') {
                    $bursts = [math]::Max($bursts,[int]$event.count)
                    if ($event.vehicle_explosion -eq $true -and $event.handle) { [void]$targetHandles.Add([int]$event.handle) }
                    $phase=if($bursts -ge $requiredBursts){'wreckage'}else{'detonation'}
                }
                if ($event.type -eq 'native_stress_finished') {
                    $stressFinished = $event.profile -eq $StressProfile.ToLowerInvariant()
                    if ($stressFinished) { $onePercentLow=$event.one_percent_low }
                    $scenarioVersion = if ($null -ne $event.scenario_version) { [int]$event.scenario_version } elseif ($null -ne $event.destroyed -and $null -ne $event.targeted) { 2 } else { 1 }
                    $targeted = [int]$event.targeted; $destroyed = [int]$event.destroyed
                    $visibleHoldMs=[long]$event.visible_hold_ms
                }
                if ($event.type -eq 'native_stress_camera_anchor') { $cameraAnchorEvent=$event }
                if ($event.type -eq 'native_stress_observation') {
                    if($event.camera){$cameraObservations+=@($event.camera)}
                    $targeted=[math]::Max($targeted,[int]$event.targeted)
                    $destroyed=[math]::Max($destroyed,[int]$event.destroyed)
                    $peakExisting=[math]::Max($peakExisting,[int]$event.existing)
                    $peakOnScreen=[math]::Max($peakOnScreen,[int]$event.on_screen)
                    if ($event.intact -eq $requiredVehicles -and $event.on_screen -eq $requiredVehicles -and $event.targeted -eq 0) { $fullLoadSamples++; $phase='formation' }
                }
                if ($event.type -eq 'game-fps' -and -not $stressFinished -and $event.payload.world_elapsed_ms -ge 4000 -and $event.payload.frame_intervals) {
                    if($event.payload.input){$inputLast=$event.payload.input}
                    $frameIntervals += $event.payload.frame_intervals
                    if ($null -ne $event.payload.physics_scratch_warnings) {
                        if ($null -eq $physicsWarningFirst) { $physicsWarningFirst=[long]$event.payload.physics_scratch_warnings }
                        $physicsWarningLast=[long]$event.payload.physics_scratch_warnings
                    }
                    $activeEndSeconds=$event.payload.world_elapsed_ms/1000.0
                    # Zero presents in an active world interval is a stall,
                    # not an invalid sample. Never hide it from the gate.
                    if ($null -ne $event.payload.fps -and [double]$event.payload.fps -ge 0) { $activeFps+= [double]$event.payload.fps; $phaseFps[$phase]+= [double]$event.payload.fps }
                    if($event.payload.io){$ioSamples+=@([pscustomobject]@{seconds=$event.payload.world_elapsed_ms/1000.0;io=$event.payload.io})}
                }
            }
        }
    }
    if ((Test-Path -LiteralPath $logPath) -and (Get-Item -LiteralPath $logPath).LastWriteTime -ge $benchmarkStarted) {
        Copy-Item -LiteralPath $logPath -Destination (Join-Path $project "artifacts/$Name-output.log") -Force
        $engineLog = Join-Path (Split-Path $logPath) 'engine.log'
        if ((Test-Path -LiteralPath $engineLog) -and (Get-Item -LiteralPath $engineLog).LastWriteTime -ge $benchmarkStarted) {
            Copy-Item -LiteralPath $engineLog -Destination (Join-Path $project "artifacts/$Name-engine.log") -Force
            # Scratchpad alone misses deformation capacity failures. Count
            # the complete engine log, including the last partial sample.
            $damagePoolWarnings=@(Select-String -LiteralPath $engineLog -SimpleMatch 'Ran out of DamageDrawItems').Count
            $deformationSkipped=@(Select-String -LiteralPath $engineLog -SimpleMatch 'Deformation is not processed due to running out of DamageDrawItems pool').Count
            $fallenVehicles=@(Select-String -LiteralPath $engineLog -SimpleMatch 'Another vehicle has fallen through the map').Count
        }
    }
}
if ($isStress) { $values=@($activeFps | Sort-Object) }
function Get-SortedMedian($sorted) {
    if ($sorted.Count -eq 0) { return $null }
    $lo=[int][math]::Floor(($sorted.Count-1)/2)
    $hi=[int][math]::Floor($sorted.Count/2)
    return ($sorted[$lo]+$sorted[$hi])/2
}
$phaseStats=[ordered]@{}
foreach($p in @('spawn','formation','detonation','wreckage')) {
    $phaseValues=@($phaseFps[$p]|Sort-Object)
    $phaseStats[$p]=[ordered]@{samples=$phaseValues.Count; min=if($phaseValues.Count){$phaseValues[0]}else{$null}; median=(Get-SortedMedian $phaseValues)}
}
$stressComplete = -not $isStress -or ($scenarioVersion -eq $requiredScenario -and $vehicles -eq $requiredVehicles -and $bursts -eq $requiredBursts -and $targeted -eq $requiredVehicles -and $targetHandles.Count -eq $requiredVehicles -and $destroyed -eq $requiredVehicles -and $stressFinished -and $fullLoadSamples -ge 5 -and (-not $CameraAnchor -or ($visibleHoldMs -ge 6000 -and $null -ne $cameraAnchorEvent)))
$measuredFrames = ($frameIntervals | Measure-Object count -Sum).Sum
$budgetMisses = ($frameIntervals | Measure-Object over_60fps_budget -Sum).Sum
$frameOverflow = ($frameIntervals | Measure-Object overflow -Sum).Sum
# The final stress event retains the exact nanosecond durations of the
# slowest 1% over the entire active window, including its final partial
# sample. The maximum is therefore the true worst interval, not a percentile
# reconstructed from rounded one-second samples. Fail closed without it.
$requiredBudgetNs = if($MinimumFps -gt 0){[long][math]::Floor(1000000000.0/$MinimumFps)}else{$null}
$tail = @($onePercentLow.slowest_ns | Where-Object {$null -ne $_})
$exactWorstNs = if($tail.Count){[long]($tail | Measure-Object -Maximum).Maximum}else{$null}
$completeExactTail = $null -ne $onePercentLow -and $onePercentLow.frames -ge 100 -and $onePercentLow.frames -le 65536 -and $tail.Count -eq [math]::Ceiling($onePercentLow.frames/100.0) -and $tail.Count -eq $onePercentLow.slow_frames -and $exactWorstNs -gt 0
$framePacingPassed = $frameIntervals.Count -ge 20 -and $measuredFrames -gt 0 -and $frameOverflow -eq 0 -and $completeExactTail -and $null -ne $requiredBudgetNs -and $exactWorstNs -le $requiredBudgetNs
$physicsIntegrityPassed = if ($null -ne $physicsWarningLast -and $null -ne $damagePoolWarnings -and $null -ne $deformationSkipped -and $null -ne $fallenVehicles) { $physicsWarningLast -eq 0 -and $damagePoolWarnings -eq 0 -and $deformationSkipped -eq 0 -and $fallenVehicles -eq 0 } else { $null }
$renderSkipped=if($null -ne $renderFirst -and $null -ne $renderLast){[long]$renderLast.skipped_draws-[long]$renderFirst.skipped_draws}else{$null}
$renderPending=if($null -ne $renderFirst -and $null -ne $renderLast){[long]$renderLast.pending_pipeline_draws-[long]$renderFirst.pending_pipeline_draws}else{$null}
$renderIntegrityPassed=($null -ne $renderSkipped -and $renderSkipped -eq 0 -and $renderPending -eq 0 -and $renderLast.validation_errors -eq 0)
$inputIntegrityPassed= -not $IsolatedInput -or ($null -ne $inputLast -and $inputLast.benchmark_isolated -eq $true -and $inputLast.key_events -eq 0 -and $inputLast.relative_mouse_events -eq 0 -and $inputLast.absolute_events -eq 0 -and $inputLast.held_count -eq 0)
$onePercentPassed = $isStress -and $report.world_confirmed -and $stressComplete -and $nativeIdentities.Count -eq 1 -and
    -not $nativeRestarted -and -not $nativeExitedEarly -and $values.Count -ge 20 -and $frameOverflow -eq 0 -and
    $physicsIntegrityPassed -and $renderIntegrityPassed -and $inputIntegrityPassed -and
    $onePercentLow.frames -ge 100 -and $onePercentLow.fps -ge $MinimumFps
$performancePassed = $report.world_confirmed -and -not $nativeRestarted -and -not $nativeExitedEarly -and $values.Count -ge 20 -and $stressComplete -and $values[0] -ge $MinimumFps -and (-not $isStress -or ($framePacingPassed -and $physicsIntegrityPassed -eq $true -and $renderIntegrityPassed -and $inputIntegrityPassed))
$gpuTotals = @($samples | ForEach-Object {
    if (@($_.gpu_process_memory).Count -gt 0) {
        [pscustomobject]@{
            dedicated_bytes = (@($_.gpu_process_memory) | Measure-Object dedicated_bytes -Sum).Sum
            shared_bytes = (@($_.gpu_process_memory) | Measure-Object shared_bytes -Sum).Sum
            committed_bytes = (@($_.gpu_process_memory) | Measure-Object committed_bytes -Sum).Sum
        }
    }
})
# CPU and process I/O deltas only for intervals with the same process set,
# entirely after the warmup. Never subtract counters across process lifetimes.
$logicalCpu=[Environment]::ProcessorCount
$steady=@($samples | Where-Object { $_.seconds -ge ($report.world_at_ms/1000.0 + 4) -and (-not $isStress -or ($null -ne $activeEndSeconds -and $_.seconds -le ($report.world_at_ms/1000.0 + $activeEndSeconds))) })
$cpuSeconds=0.0; $wallSeconds=0.0; $ioRead=0.0; $ioWrite=0.0; $ioSeconds=0.0; $intervalCount=0
for($i=1;$i -lt $steady.Count;$i++) {
    $a=$steady[$i-1];$b=$steady[$i];$dt=$b.seconds-$a.seconds
    if($dt -le 0 -or $a.members.Count -ne $b.members.Count){continue}
    $old=@{};foreach($m in $a.members){$old[[int]$m.pid]=$m}
    $valid=$true;$validIo=$true;$cpu=0.0;$read=0.0;$write=0.0
    foreach($m in $b.members){
        $p=$old[[int]$m.pid]
        if(!$p -or $null -eq $m.created -or $m.created -ne $p.created -or $m.cpu_seconds -lt $p.cpu_seconds){$valid=$false;break}
        $cpu+=$m.cpu_seconds-$p.cpu_seconds
        if($null -eq $m.read_transfer_bytes -or $null -eq $p.read_transfer_bytes -or $null -eq $m.write_transfer_bytes -or $null -eq $p.write_transfer_bytes -or $m.read_transfer_bytes -lt $p.read_transfer_bytes -or $m.write_transfer_bytes -lt $p.write_transfer_bytes){$validIo=$false}
        else{$read+=[double]$m.read_transfer_bytes-[double]$p.read_transfer_bytes;$write+=[double]$m.write_transfer_bytes-[double]$p.write_transfer_bytes}
    }
    if($valid){$cpuSeconds+=$cpu;$wallSeconds+=$dt;$intervalCount++;if($validIo){$ioRead+=$read;$ioWrite+=$write;$ioSeconds+=$dt}}
}
$enginePeaks=@(foreach($sample in $steady){if(@($sample.gpu_engines).Count){($sample.gpu_engines | Group-Object engine | ForEach-Object { [math]::Min(100,($_.Group | Measure-Object utilization_pct -Sum).Sum) } | Measure-Object -Maximum).Maximum}})
$diskSamples=@($steady | ForEach-Object { if($null -ne $_.system_physical_disk){$_.system_physical_disk} })
$assetDelta=[ordered]@{}
if($ioSamples.Count -ge 2){
    $firstIo=$ioSamples[0];$lastIo=$ioSamples[-1];$assetDelta['seconds']=$lastIo.seconds-$firstIo.seconds
    foreach($field in @('hot_hits','disk_hits','disk_coalesced_reads','disk_verified_payload_bytes','disk_lookup_ms','disk_verify_ms','disk_db_wait_ms','disk_store_ms','transport_fetches','decoded_asset_bytes','network_fetch_ms','disk_lru_batches','disk_lru_entries','hints_completed')){
        $beforeIo=$firstIo.io.$field;$afterIo=$lastIo.io.$field
        if($null -ne $beforeIo -and $null -ne $afterIo -and $afterIo -ge $beforeIo){$assetDelta[$field]=$afterIo-$beforeIo}
    }
}
$summary = [ordered]@{
    name=$Name; map=$Map; fps_option=$Fps; world_confirmed=$report.world_confirmed
    executable_path=$exe; executable_sha256=$launcherHash; adjacent_runtime_sha256=$runtimeHash
    host_memory_before=$hostBefore; external_compiler_samples=@($samples|Where-Object {@($_.concurrent_compilers).Count -gt 0}).Count
    preflight_min_available_ram_mib=$MinAvailableRamMiB; preflight_min_commit_headroom_mib=$MinCommitHeadroomMiB; host_commit_headroom_before_mib=$commitHeadroomMiB
    severe_memory_pressure_observed=(@($samples|Where-Object {$_.system_memory.AvailableMBytes -lt 512}).Count -gt 0)
    one_percent_low=$onePercentLow; one_percent_low_passed=[bool]$onePercentPassed
    renderer_profile=if($Tuned){'tuned-experimental'}else{'inherited'}; renderer_environment=$rendererConfig
    gpu_logs=[bool]$GpuLogs
    warmup=$Warmup; warm_pipeline_limit=$rendererConfig['WGR_WARM_PIPELINE_LIMIT']; peak_live_pipelines=$peakLivePipelines; render_skipped_active=$renderSkipped; render_pending_active=$renderPending; render_integrity_passed=$renderIntegrityPassed
    first_frame_ms=$report.diagnostic.first_frame_ms; world_ms=$report.world_at_ms
    samples=$values.Count; fps_median=(Get-SortedMedian $values); stress_phase_fps=$phaseStats
    required_minimum_fps=$MinimumFps; performance_gate_passed=[bool]$performancePassed
    native_process_count=$nativeIdentities.Count; native_restarted=$nativeRestarted; native_exited_early=$nativeExitedEarly
    stress_enabled=$isStress; stress_profile=$StressProfile; stress_scenario_version=$scenarioVersion; stress_complete=$stressComplete; stress_vehicles=$vehicles; stress_bursts=$bursts; stress_targeted=$targeted; stress_unique_targets=$targetHandles.Count; stress_destroyed=$destroyed; stress_required_destroyed=$requiredVehicles; world_duration_seconds=$worldDuration; stress_active_end_seconds=$activeEndSeconds
    stress_required_vehicles=$requiredVehicles; stress_required_bursts=$requiredBursts; stress_peak_existing=$peakExisting; stress_peak_on_screen=$peakOnScreen; stress_full_load_samples=$fullLoadSamples
    stress_visible_hold_ms=$visibleHoldMs; stress_camera_anchor=$cameraAnchorEvent; stress_camera_observations=$cameraObservations
    input_isolation_passed=$inputIntegrityPassed; input_final=$inputLast
    frame_pacing_windows=$frameIntervals.Count; frame_intervals_measured=$measuredFrames; frames_over_16_667ms=$budgetMisses
    required_frame_budget_ms=if($null -ne $requiredBudgetNs){$requiredBudgetNs/1000000.0}else{$null}; exact_active_worst_frame_ms=if($null -ne $exactWorstNs){$exactWorstNs/1000000.0}else{$null}; exact_active_tail_complete=[bool]$completeExactTail
    frame_interval_max_ms=if($measuredFrames){($frameIntervals|Measure-Object max_us -Maximum).Maximum/1000}else{$null}
    frame_interval_worst_window_p99_ms=if($measuredFrames){($frameIntervals|Measure-Object p99_us -Maximum).Maximum/1000}else{$null}
    frame_pacing_passed=[bool]$framePacingPassed
    physics_scratch_warnings_active=if($null -ne $physicsWarningFirst -and $null -ne $physicsWarningLast){$physicsWarningLast-$physicsWarningFirst}else{$null}
    physics_scratch_warnings_total=$physicsWarningLast; physics_integrity_passed=$physicsIntegrityPassed
    physics_damage_pool_warnings=$damagePoolWarnings; physics_deformation_skipped=$deformationSkipped; physics_vehicles_fallen_through_map=$fallenVehicles
    fps_p10=if($values.Count){$values[[int][math]::Floor(($values.Count-1)*0.1)]}else{$null}
    fps_min=if($values.Count){$values[0]}else{$null}; fps_max=if($values.Count){$values[-1]}else{$null}
    linear_memory=$report.diagnostic.memory; configuration=$report.diagnostic.configuration
    cache=$report.cache; peak_private_bytes=($samples|Measure-Object private_bytes -Maximum).Maximum
    peak_working_bytes=($samples|Measure-Object working_bytes -Maximum).Maximum
    gpu_samples=$gpuTotals.Count
    peak_gpu_dedicated_bytes=($gpuTotals|Measure-Object dedicated_bytes -Maximum).Maximum
    peak_gpu_shared_bytes=($gpuTotals|Measure-Object shared_bytes -Maximum).Maximum
    peak_gpu_committed_bytes=($gpuTotals|Measure-Object committed_bytes -Maximum).Maximum
    resource_counters=[bool]$ResourceCounters; resource_steady_samples=$steady.Count; resource_cpu_intervals=$intervalCount; logical_cpu_count=$logicalCpu
    steady_cpu_pct=if($wallSeconds -gt 0){100*$cpuSeconds/($wallSeconds*$logicalCpu)}else{$null}
    steady_cpu_core_ms_per_frame_estimate=if($wallSeconds -gt 0 -and $values.Count -gt 0 -and ($values|Measure-Object -Average).Average -gt 0){1000*$cpuSeconds/$wallSeconds/($values|Measure-Object -Average).Average}else{$null}
    steady_process_read_mib_per_sec=if($ioSeconds -gt 0){$ioRead/$ioSeconds/1MB}else{$null}
    steady_process_write_mib_per_sec=if($ioSeconds -gt 0){$ioWrite/$ioSeconds/1MB}else{$null}
    steady_gpu_engine_samples=$enginePeaks.Count
    steady_gpu_busiest_engine_mean_pct=if($enginePeaks.Count){($enginePeaks|Measure-Object -Average).Average}else{$null}
    steady_gpu_busiest_engine_peak_pct=if($enginePeaks.Count){($enginePeaks|Measure-Object -Maximum).Maximum}else{$null}
    steady_system_disk_read_mib_per_sec=if($diskSamples.Count){($diskSamples|Measure-Object DiskReadBytesPersec -Average).Average/1MB}else{$null}
    steady_system_disk_write_mib_per_sec=if($diskSamples.Count){($diskSamples|Measure-Object DiskWriteBytesPersec -Average).Average/1MB}else{$null}
    asset_io_steady_delta=$assetDelta
    asset_io_last_snapshot=if($ioSamples.Count){$ioSamples[-1].io}else{$null}
    minimum_available_ram_mib=($samples.system_memory|Measure-Object AvailableMBytes -Minimum).Minimum
    peak_system_pages_input_per_sec=($samples.system_memory|Measure-Object PagesInputPersec -Maximum).Maximum
    free_disk_before=$before; free_disk_after=(Get-PSDrive C).Free
    visible_main_window_observed=(@($samples | Where-Object visible_main_window).Count -gt 0)
    measurement="$worldDuration s após evento de mundo; FPS de submissão, não scanout. CPU por tempo de processador normalizado por CPUs lógicas, estimativa por frame usando FPS médio da janela oficial; amostras de recursos são mais esparsas. I/O do processo inclui arquivos, rede e dispositivos; disco físico e paginação são do sistema inteiro. Utilização GPU é o maior motor por amostra, não soma de motores distintos. Working sets podem conter páginas compartilhadas; memória GPU não equivale a heap Wasm."
}
$summary | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $project "artifacts/perf-$Name-summary.json")
$summary | ConvertTo-Json -Depth 5
if (-not $report.world_confirmed) { throw 'O mundo não foi confirmado; FPS de loading não conta.' }
if (($isStress -or $MinimumFps -gt 0) -and -not $performancePassed) { throw ('Gate reprovado: carga incompleta, reinício, FPS abaixo de {0}, frame acima do orçamento de {1} ms, falha de física ou integridade gráfica.' -f $MinimumFps,($requiredBudgetNs/1000000.0)) }
