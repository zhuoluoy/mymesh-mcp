param(
    [Parameter(Mandatory = $false)]
    [string]$ProjectId = "",

    [Parameter(Mandatory = $false)]
    [string]$ServiceName = "mymesh-mcp",

    [Parameter(Mandatory = $false)]
    [string]$Region = "us-west1",

    [Parameter(Mandatory = $false)]
    [string]$Timezone = "Asia/Shanghai",

    [Parameter(Mandatory = $false)]
    [string]$ICloudUsernameSecret = "icloud-username",

    [Parameter(Mandatory = $false)]
    [string]$ICloudPasswordSecret = "icloud-password",

    [Parameter(Mandatory = $false)]
    [string]$AuthTokenSecret = "",

    [Parameter(Mandatory = $false)]
    [string]$ConfigSecret = "",

    [Parameter(Mandatory = $false)]
    [switch]$UseEnvVarsInsteadOfSecrets,

    [Parameter(Mandatory = $false)]
    [switch]$AllowUnauthenticated
)

$ErrorActionPreference = "Stop"

# Cloud Run is a regional service (e.g. us-west1), not zonal (e.g. us-west1-c).
# Automatically normalize a Compute Engine zone into its parent region if passed.
if ($Region -match "^([a-z]+-[a-z]+\d+)-[a-z]$") {
    $NormalizedRegion = $Matches[1]
    Write-Warning "Cloud Run 是区域级服务，不支持可用区 '$Region'，已自动转换为区域 '$NormalizedRegion'。"
    $Region = $NormalizedRegion
}

$DeployArgs = @(
    "run", "deploy", $ServiceName,
    "--source", ".",
    "--region", $Region,
    "--port", "8080",
    "--memory", "256Mi",
    "--cpu", "1",
    "--min-instances", "0",
    "--max-instances", "5",
    "--quiet"
)

if ($ProjectId) {
    $DeployArgs += @("--project", $ProjectId)
}

$EnvVars = @("DEFAULT_TIMEZONE=$Timezone")
if ($env:ICLOUD_CALDAV_URL)      { $EnvVars += "ICLOUD_CALDAV_URL=$($env:ICLOUD_CALDAV_URL)" }
if ($env:ICLOUD_FAMILY_CALENDAR) { $EnvVars += "ICLOUD_FAMILY_CALENDAR=$($env:ICLOUD_FAMILY_CALENDAR)" }

if ($UseEnvVarsInsteadOfSecrets) {
    if (-not $env:ICLOUD_USERNAME -or -not $env:ICLOUD_PASSWORD) {
        Write-Error "指定了 -UseEnvVarsInsteadOfSecrets，但当前终端未设置 ICLOUD_USERNAME 或 ICLOUD_PASSWORD。"
        exit 1
    }
    $EnvVars += "ICLOUD_USERNAME=$($env:ICLOUD_USERNAME)"
    $EnvVars += "ICLOUD_PASSWORD=$($env:ICLOUD_PASSWORD)"
    if ($env:MYMESH_AUTH_TOKEN) {
        $EnvVars += "MYMESH_AUTH_TOKEN=$($env:MYMESH_AUTH_TOKEN)"
    }
} else {
    $Secrets = @()
    if ($ConfigSecret) {
        $Secrets += "MYMESH_CONFIG_JSON=${ConfigSecret}:latest"
    } else {
        $Secrets += "ICLOUD_USERNAME=${ICloudUsernameSecret}:latest"
        $Secrets += "ICLOUD_PASSWORD=${ICloudPasswordSecret}:latest"
    }

    if ($AuthTokenSecret) {
        $Secrets += "MYMESH_AUTH_TOKEN=${AuthTokenSecret}:latest"
    } elseif ($env:MYMESH_AUTH_TOKEN) {
        $EnvVars += "MYMESH_AUTH_TOKEN=$($env:MYMESH_AUTH_TOKEN)"
    }

    $DeployArgs += @("--update-secrets", ($Secrets -join ","))
}

$DeployArgs += @("--set-env-vars", ($EnvVars -join ","))

if ($AllowUnauthenticated) {
    if (-not $AuthTokenSecret -and -not $ConfigSecret -and -not $env:MYMESH_AUTH_TOKEN) {
        Write-Warning "启用了 -AllowUnauthenticated 但未配置 MYMESH_AUTH_TOKEN（或 -AuthTokenSecret），强烈建议配置 Bearer 鉴权保护个人网格接口！"
    }
    $DeployArgs += "--allow-unauthenticated"
} else {
    $DeployArgs += "--no-allow-unauthenticated"
}

Write-Host "正在部署 MyMesh ($ServiceName) 到 Google Cloud Run (region=$Region)..." -ForegroundColor Cyan
& gcloud @DeployArgs
