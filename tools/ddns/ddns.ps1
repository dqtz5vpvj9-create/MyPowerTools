[CmdletBinding()]
param(
    [ValidateSet('update', 'watch', 'status', 'list')]
    [string]$Command = 'status',
    [string]$ConfigPath = '',
    [string]$OverrideIp = '',
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Resolve-ConfigPath {
    if (-not [string]::IsNullOrWhiteSpace($ConfigPath)) {
        return [IO.Path]::GetFullPath($ConfigPath)
    }
    $candidates = @(
        (Join-Path $PSScriptRoot 'ddns-config.json'),
        (Join-Path $env:LOCALAPPDATA 'MyPowerTools\ddns\ddns-config.json')
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }
    throw "ddns-config.json was not found. Looked in: $($candidates -join ', ')"
}

function Read-Config {
    param([Parameter(Mandatory = $true)][string]$Path)

    $config = Get-Content -Raw -LiteralPath $Path | ConvertFrom-Json
    if ([string]::IsNullOrWhiteSpace([string]$config.mainDomain) -or
        [string]::IsNullOrWhiteSpace([string]$config.subDomain) -or
        [string]::IsNullOrWhiteSpace([string]$config.secretId) -or
        [string]::IsNullOrWhiteSpace([string]$config.secretToken)) {
        throw "ddns-config.json is incomplete: mainDomain/subDomain/secretId/secretToken are required."
    }
    return $config
}

function Resolve-DataRoot {
    param([Parameter(Mandatory = $true)][pscustomobject]$Config)

    if (-not [string]::IsNullOrWhiteSpace([string]$Config.dataRoot)) {
        return [IO.Path]::GetFullPath([string]$Config.dataRoot)
    }
    return (Join-Path $env:LOCALAPPDATA 'MyPowerTools\ddns')
}

function Invoke-DdnsHttp {
    param(
        [Parameter(Mandatory)][uri]$Uri,
        [Parameter(Mandatory)][int]$TimeoutSec,
        [hashtable]$Body
    )
    if ($null -eq $script:ddnsHttpClient) {
        $script:ddnsHttpClient = [Net.Http.HttpClient]::new()
    }
    $deadline = [Threading.CancellationTokenSource]::new([TimeSpan]::FromSeconds($TimeoutSec))
    $content = $null
    $response = $null
    try {
        if ($null -eq $Body) {
            $response = $script:ddnsHttpClient.GetAsync($Uri, $deadline.Token).GetAwaiter().GetResult()
        }
        else {
            $fields = [Collections.Generic.Dictionary[string,string]]::new()
            foreach ($key in $Body.Keys) { $fields.Add($key, [string]$Body[$key]) }
            $content = [Net.Http.FormUrlEncodedContent]::new($fields)
            $response = $script:ddnsHttpClient.PostAsync($Uri, $content, $deadline.Token).GetAwaiter().GetResult()
        }
        $response.EnsureSuccessStatusCode() | Out-Null
        return $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
    }
    finally {
        if ($null -ne $response) { $response.Dispose() }
        if ($null -ne $content) { $content.Dispose() }
        $deadline.Dispose()
    }
}

function Get-WanIp {
    param([Parameter(Mandatory = $true)][pscustomobject]$Config)

    if (-not [string]::IsNullOrWhiteSpace($OverrideIp)) {
        return $OverrideIp.Trim()
    }

    $source = [string]$Config.ipSource
    if ($source -in @('internet', 'wan')) {
        foreach ($endpoint in @('https://api.ipify.org', 'https://ifconfig.me/ip')) {
            try {
                $candidate = ([string](Invoke-DdnsHttp -Uri $endpoint -TimeoutSec 15)).Trim()
                $parsed = $null
                if ($candidate -match '^\d{1,3}(\.\d{1,3}){3}$' -and
                    [Net.IPAddress]::TryParse($candidate, [ref]$parsed)) {
                    return $candidate
                }
            }
            catch {
                # try the next endpoint
            }
        }
        throw "Unable to determine public IP from external sources."
    }

    # adapter: match the physical adapter by description, e.g. "Realtek USB 2.5GbE Family Controller"
    $adapterDescription = [string]$Config.adapterDescription
    if ([string]::IsNullOrWhiteSpace($adapterDescription)) {
        throw "ipSource 'adapter' requires adapterDescription in ddns-config.json."
    }

    # Get-NetAdapter can return a null Description in SSH/non-interactive
    # sessions; CIM exposes the same hardware description reliably.
    $adapters = @(Get-CimInstance Win32_NetworkAdapter -ErrorAction SilentlyContinue |
        Where-Object { $_.NetConnectionStatus -eq 2 -and $_.Name -like "*$adapterDescription*" })
    if ($adapters.Count -eq 0) {
        $adapters = @(Get-NetAdapter -ErrorAction SilentlyContinue |
            Where-Object { $_.Status -eq 'Up' -and $_.Description -like "*$adapterDescription*" })
    }
    foreach ($adapter in $adapters) {
        # CIM's Index identifies the Win32 device, not the TCP/IP interface.
        # Get-NetAdapter exposes the same interface identifier as ifIndex.
        $interfaceIndex = if ($null -ne $adapter.InterfaceIndex) { $adapter.InterfaceIndex } else { $adapter.ifIndex }
        $address = Get-NetIPAddress -InterfaceIndex $interfaceIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Where-Object { $_.IPAddress -notlike '169.254.*' -and $_.IPAddress -ne '127.0.0.1' -and $_.PrefixOrigin -ne 'WellKnown' } |
            Select-Object -First 1
        if ($null -ne $address) {
            return $address.IPAddress
        }
    }

    throw "No IPv4 address found on adapter matching '*$adapterDescription*'. Run ipconfig /all to check adapter names."
}

function Invoke-DnspodApi {
    param(
        [Parameter(Mandatory = $true)][string]$Action,
        [Parameter(Mandatory = $true)][hashtable]$Params,
        [Parameter(Mandatory = $true)][pscustomobject]$Config
    )

    $body = @{
        login_token = "$([string]$Config.secretId),$([string]$Config.secretToken)"
        format = 'json'
    }
    foreach ($key in $Params.Keys) {
        $body[$key] = $Params[$key]
    }

    $response = Invoke-DdnsHttp -Uri "https://dnsapi.cn/$Action" -Body $body -TimeoutSec 20 | ConvertFrom-Json
    if ($Action -eq 'Record.List' -and [string]$response.status.code -eq '10') {
        return [pscustomobject]@{ records = @() }
    }
    if ([string]$response.status.code -ne '1') {
        throw "DNSPod $Action failed: $($response.status.message) (code $($response.status.code))"
    }
    return $response
}

function Write-Log {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Line
    )

    $parent = Split-Path -Parent $Path
    if (-not [string]::IsNullOrWhiteSpace($parent)) {
        New-Item -ItemType Directory -Path $parent -Force | Out-Null
    }
    Add-Content -LiteralPath $Path -Value $Line -Encoding UTF8
}

function Invoke-Update {
    param(
        [Parameter(Mandatory = $true)][pscustomobject]$Config,
        [Parameter(Mandatory = $true)][string]$DataRoot
    )

    $statePath = Join-Path $DataRoot 'ddns-state.json'
    $logPath = Join-Path $DataRoot 'ddns.log'
    $domain = [string]$Config.mainDomain
    $subDomain = [string]$Config.subDomain
    $recordName = if ([string]::IsNullOrWhiteSpace($subDomain)) { $domain } else { "$subDomain.$domain" }

    $wanIp = Get-WanIp -Config $Config
    $parsedIp = $null
    if ($wanIp -notmatch '^\d{1,3}(\.\d{1,3}){3}$' -or
        -not [Net.IPAddress]::TryParse($wanIp, [ref]$parsedIp) -or
        $parsedIp.AddressFamily -ne [Net.Sockets.AddressFamily]::InterNetwork) {
        throw "Invalid IPv4 address: $wanIp"
    }
    $records = @((Invoke-DnspodApi -Action 'Record.List' -Params @{
        domain = $domain
        sub_domain = $subDomain
        record_type = 'A'
    } -Config $Config).records)

    # 保留哪一条：优先保留取值已等于当前 WAN IP 的记录，否则保留第一条。
    $primary = $null
    if ($records.Count -gt 0) {
        $primary = @($records | Where-Object { [string]$_.value -eq $wanIp })[0]
        if ($null -eq $primary) {
            $primary = $records[0]
        }
    }

    $domainIp = if ($null -ne $primary) { [string]$primary.value } else { '' }
    $now = Get-Date

    $updated = $false
    $message = ''
    $recordId = ''
    if ($null -eq $primary) {
        $result = Invoke-DnspodApi -Action 'Record.Create' -Params @{
            domain = $domain
            sub_domain = $subDomain
            record_type = 'A'
            record_line = '默认'
            value = $wanIp
            ttl = [string]$Config.ttlSeconds
        } -Config $Config
        $recordId = [string]$result.record.id
        $updated = $true
        $message = "created $recordName -> $wanIp"
    }
    else {
        $recordId = [string]$primary.id
        if ([string]$primary.value -eq $wanIp -and -not $Force) {
            $message = "IP dont need UPDATE... ($recordName already $wanIp)"
        }
        else {
            Invoke-DnspodApi -Action 'Record.Modify' -Params @{
                domain = $domain
                record_id = $recordId
                sub_domain = $subDomain
                record_type = 'A'
                record_line = '默认'
                value = $wanIp
                ttl = [string]$Config.ttlSeconds
            } -Config $Config | Out-Null
            $updated = $true
            $message = "updated $recordName -> $wanIp"
        }
    }

    # 只在记录确实被写入时才按覆盖语义清理同名多余 A 记录，避免每分钟轮询都删记录。
    if ($updated -and [bool]$Config.clearSameNameRecords -and $records.Count -gt 1) {
        $removed = 0
        foreach ($extra in $records | Where-Object { [string]$_.id -ne $recordId }) {
            Invoke-DnspodApi -Action 'Record.Remove' -Params @{
                domain = $domain
                record_id = [string]$extra.id
            } -Config $Config | Out-Null
            $removed++
        }
        Write-Log -Path $logPath -Line "$($now.ToString('yyyy-MM-dd HH:mm:ss')) removed $removed duplicate A record(s) for $recordName"
    }

    $state = [ordered]@{
        schemaVersion = 1
        provider = 'tencent-dnspod'
        checkedAt = $now.ToString('yyyy-MM-dd HH:mm:ss')
        checkedAtUtc = $now.ToUniversalTime().ToString('O')
        wanIp = $wanIp
        domainIp = $domainIp
        record = $recordName
        recordId = $recordId
        updated = $updated
        message = $message
    }
    $state | ConvertTo-Json | Set-Content -LiteralPath $statePath -Encoding UTF8

    Write-Log -Path $logPath -Line "$($now.ToString('yyyy-MM-dd HH:mm:ss')) WAN-IP: $wanIp"
    Write-Log -Path $logPath -Line "$($now.ToString('yyyy-MM-dd HH:mm:ss')) DOMAIN-IP: $domainIp"
    Write-Log -Path $logPath -Line "$($now.ToString('yyyy-MM-dd HH:mm:ss')) $message"

    return [pscustomobject]$state
}

function Read-Configuration {
    try {
        $resolvedConfigPath = Resolve-ConfigPath
        $resolvedConfig = Read-Config -Path $resolvedConfigPath
        $resolvedDataRoot = Resolve-DataRoot -Config $resolvedConfig
        New-Item -ItemType Directory -Path $resolvedDataRoot -Force | Out-Null
        return [pscustomobject]@{
            Config = $resolvedConfig
            DataRoot = $resolvedDataRoot
            Message = ''
        }
    }
    catch {
        $message = $_.Exception.Message
        if ($Command -eq 'status') {
            [ordered]@{
                schemaVersion = 1
                provider = 'tencent-dnspod'
                configured = $false
                checkedAt = $null
                wanIp = $null
                domainIp = $null
                updated = $false
                message = $message
            } | ConvertTo-Json
            exit 0
        }
        if ($Command -eq 'watch') {
            return [pscustomobject]@{
                Config = $null
                DataRoot = (Join-Path $env:LOCALAPPDATA 'MyPowerTools\ddns')
                Message = $message
            }
        }
        throw
    }
}

$configuration = Read-Configuration
$config = $configuration.Config
$dataRoot = $configuration.DataRoot

switch ($Command) {
    'update' {
        $state = Invoke-Update -Config $config -DataRoot $dataRoot
        $state | ConvertTo-Json
    }
    'watch' {
        while ($true) {
            $intervalSeconds = 60
            try {
                if ($null -eq $configuration.Config) {
                    throw "CONFIG-MISSING: $($configuration.Message)"
                }
                $minutes = [Math]::Max(1, [int]$configuration.Config.checkIntervalMinutes)
                $intervalSeconds = [int]($minutes * 60L)
                Invoke-Update -Config $configuration.Config -DataRoot $configuration.DataRoot | Out-Null
            }
            catch {
                $failure = $_.Exception.Message
                try {
                    Write-Log -Path (Join-Path $configuration.DataRoot 'ddns.log') -Line "$(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') ERROR: $failure"
                }
                catch {
                    [Console]::Error.WriteLine("DDNS: $failure. Log unavailable: $($_.Exception.Message)")
                }
            }
            Start-Sleep -Seconds $intervalSeconds
            $configuration = Read-Configuration
        }
    }
    'status' {
        $statePath = Join-Path $dataRoot 'ddns-state.json'
        if (Test-Path -LiteralPath $statePath -PathType Leaf) {
            Get-Content -Raw -LiteralPath $statePath
        }
        else {
            '{"schemaVersion":1,"checkedAt":null,"wanIp":null,"domainIp":null,"updated":false,"message":"No update has run yet."}'
        }
    }
    'list' {
        (Invoke-DnspodApi -Action 'Record.List' -Params @{
            domain = [string]$config.mainDomain
            sub_domain = [string]$config.subDomain
            record_type = 'A'
        } -Config $config).records | ConvertTo-Json -Depth 5
    }
}
