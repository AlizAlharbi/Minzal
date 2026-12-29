<#
Times Minzal and Internet Download Manager on the same files, on Windows.

    powershell -ExecutionPolicy Bypass -File compare-idm.ps1 -Minzal C:\path\minzal-cli.exe -Tools C:\path

Call it from a PowerShell prompt instead to give several -Internet addresses.

-Tools is the folder with netsim.exe and origin.exe. The programs take turns.
Each time runs from giving the command until the whole file has its final name
and nobody is writing to it. Files on the simulated lines are then checked byte
by byte. IDM's settings are not changed; its own number of connections is used.
Minzal runs twice: with its default, and with -SameConnections connections.
#>
param(
    [Parameter(Mandatory)] [string]$Minzal,
    [Parameter(Mandatory)] [string]$Tools,
    [string]$Idm = "${env:ProgramFiles(x86)}\Internet Download Manager\IDMan.exe",
    [int]$SameConnections = 8,
    [int]$Rounds = 3,
    [string[]]$Only = @("far", "limited", "uneven", "direct"),
    [string[]]$Internet = @(),
    # Some servers refuse an address with something added. IDM asks a question about
    # an address it knows, so then each address can be used for one round only.
    [switch]$PlainAddress,
    [int]$Port = 18190
)
$ErrorActionPreference = "Stop"
$work = Join-Path $env:TEMP "minzal-idm-bench"
New-Item -ItemType Directory -Force $work | Out-Null
# name: round trip ms, Mbit/s per connection, Mbit/s in all, uneven, MB
$lines = [ordered]@{
    far     = @(150, 0, 500, 0, 100)
    limited = @(60, 20, 0, 0, 100)
    uneven  = @(60, 40, 0, 1, 100)
    direct  = @(0, 0, 0, 0, 1000)
}
$run = Get-Date -Format "HHmmss"
$count = 0
$peaks = @{}

function Wait-File([string]$path, [long]$size, [int]$seconds) {
    $end = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $end) {
        $f = [IO.FileInfo]::new($path)
        if ($f.Exists -and $f.Length -eq $size) {
            try { $f.Open("Open", "Read", "None").Dispose(); return $true } catch { }
        }
        [Threading.Thread]::Sleep(10)
    }
    return $false
}

function Measure-One([string]$tool, [string]$url, [long]$size, [bool]$check) {
    $script:count++
    $name = "t$run-$script:count.bin"
    $path = Join-Path $work $name
    $proc = $null
    $clock = [Diagnostics.Stopwatch]::StartNew()
    if ($tool -eq "IDM") {
        Start-Process $Idm -ArgumentList "/n", "/d", "`"$url`"", "/p", "`"$work`"", "/f", $name
    } else {
        $x = if ($tool -eq "Minzal") { 32 } else { $SameConnections }
        $proc = Start-Process $Minzal -PassThru -WindowStyle Hidden -ArgumentList "get", "`"$url`"", "-o", "`"$path`"", "-x", $x, "-q"
    }
    $done = Wait-File $path $size 180
    $time = $clock.Elapsed.TotalSeconds
    # Left running, it would slow down the ones after it. IDM cannot be told to stop.
    if (-not $done -and $proc -and -not $proc.HasExited) { Stop-Process -Id $proc.Id }
    if (-not $done) { Write-Host "  $tool did not finish $url in 180 s"; return $null }
    if ($check) {
        $peak = [int](Invoke-WebRequest "http://127.0.0.1:$Port/peak" -UseBasicParsing).Content
        $script:peaks[$tool] = [math]::Max($peak, [int]$script:peaks[$tool])
        $answer = & "$Tools\origin.exe" check $path $size
        if ($LASTEXITCODE -ne 0) { Write-Host "  $tool saved a wrong file: $answer"; Remove-Item $path; return $null }
    } else {
        $script:hashes += "$tool $((Get-FileHash $path).Hash)"
    }
    Remove-Item $path
    return $time
}

function Compare-Tools([string]$title, [scriptblock]$address, [long]$size, [bool]$check) {
    Write-Host "`n$title, $([math]::Round($size / 1MB)) MB, $Rounds rounds"
    $script:peaks = @{}
    $script:hashes = @()
    $times = [ordered]@{ "Minzal" = @(); "Minzal x$SameConnections" = @(); "IDM" = @() }
    for ($r = 0; $r -lt $Rounds; $r++) {
        $order = @($times.Keys)
        if ($r % 2) { [array]::Reverse($order) }
        foreach ($tool in $order) {
            $t = Measure-One $tool (& $address) $size $check
            if ($null -ne $t) { $times[$tool] += $t }
            Start-Sleep -Milliseconds 500
        }
    }
    foreach ($tool in $times.Keys) {
        $t = @($times[$tool] | Sort-Object)
        if (-not $t.Count) { Write-Host ("  {0,-10} no result" -f $tool); continue }
        $m = [int][math]::Floor($t.Count / 2)
        $median = if ($t.Count % 2) { $t[$m] } else { ($t[$m - 1] + $t[$m]) / 2 }
        Write-Host ("  {0,-10} {1,7:N2} s   (from {2:N2} to {3:N2}, {4} runs{5})" -f $tool, $median, $t[0], $t[-1], $t.Count, $(if ($check) { ", up to $($script:peaks[$tool]) connections" }))
    }
    # The right content is not known here, so it is shown for comparison.
    $script:hashes | Group-Object | ForEach-Object { Write-Host "  SHA-256 $($_.Name), $($_.Count) runs" }
}

# IDM stays open between runs, so that its start-up time is not counted.
if (-not (Get-Process IDMan -ErrorAction SilentlyContinue)) { Start-Process $Idm -ArgumentList "/n"; Start-Sleep 5 }

$started = @()
try {
    $started += Start-Process "$Tools\origin.exe" -ArgumentList "serve", "127.0.0.1:$Port" -PassThru -WindowStyle Hidden
    foreach ($name in $lines.Keys | Where-Object { $Only -contains $_ }) {
        $rtt, $each, $total, $uneven, $mb = $lines[$name]
        $size = [long]$mb * 1MB
        $p = $Port
        $relay = $null
        if ($name -ne "direct") {
            $p = $Port + 1
            $relay = Start-Process "$Tools\netsim.exe" -PassThru -WindowStyle Hidden -ArgumentList "127.0.0.1:$p", "127.0.0.1:$Port", $rtt, $each, $total, $uneven
            $started += $relay
        }
        Start-Sleep 1
        # A new address each time: IDM asks a question about one it knows.
        Compare-Tools $name { "http://127.0.0.1:$p/r$run-$($script:count)-$size.bin" } $size $true
        if ($relay) { Stop-Process -Id $relay.Id; Start-Sleep 1 }
    }
    foreach ($url in $Internet) {
        # Asks for one byte: some servers refuse HEAD, or programs that call themselves a browser.
        $size = [long]((curl.exe -sSL -r 0-0 -o NUL -D - $url | Select-String "^content-range: bytes 0-0/(\d+)" | Select-Object -Last 1).Matches[0].Groups[1].Value)
        Compare-Tools $url { if ($PlainAddress) { $url } else { "$url`?r=$run$($script:count)" } } $size $false
    }
} finally {
    $started | Where-Object { -not $_.HasExited } | ForEach-Object { Stop-Process -Id $_.Id }
}
