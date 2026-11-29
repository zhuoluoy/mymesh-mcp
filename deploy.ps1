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
    [string]$BarkDeviceKeySecret = "bark-device-key",

    [Parameter(Mandatory = $false)]
    [string]$AuthTokenSecret = "mymesh-auth-token",

    [Parameter(Mandatory = $false)]
    [string]$OAuthPasswordSecret = "",

    [Parameter(Mandatory = $false)]
    [string]$ConfigSecret = "mymesh-config-json",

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
if ($env:ICLOUD_CALDAV_URL) { $EnvVars += "ICLOUD_CALDAV_URL=$($env:ICLOUD_CALDAV_URL)" }
if ($env:ICLOUD_FAMILY_CALENDAR) { $EnvVars += "ICLOUD_FAMILY_CALENDAR=$($env:ICLOUD_FAMILY_CALENDAR)" }
if ($env:BARK_SERVER_URL) { $EnvVars += "BARK_SERVER_URL=$($env:BARK_SERVER_URL)" }
if ($env:BARK_DEFAULT_TITLE) { $EnvVars += "BARK_DEFAULT_TITLE=$($env:BARK_DEFAULT_TITLE)" }
if ($env:BARK_DEFAULT_GROUP) { $EnvVars += "BARK_DEFAULT_GROUP=$($env:BARK_DEFAULT_GROUP)" }
if ($env:MYMESH_PUBLIC_URL) { $EnvVars += "MYMESH_PUBLIC_URL=$($env:MYMESH_PUBLIC_URL)" }
if ($env:MYMESH_OAUTH_ENABLED) { $EnvVars += "MYMESH_OAUTH_ENABLED=$($env:MYMESH_OAUTH_ENABLED)" }
if ($env:MYMESH_OAUTH_CLIENT_ID) { $EnvVars += "MYMESH_OAUTH_CLIENT_ID=$($env:MYMESH_OAUTH_CLIENT_ID)" }
if ($env:MYMESH_OAUTH_CLIENT_SECRET) { $EnvVars += "MYMESH_OAUTH_CLIENT_SECRET=$($env:MYMESH_OAUTH_CLIENT_SECRET)" }
if ($env:MYMESH_OAUTH_SECRET) { $EnvVars += "MYMESH_OAUTH_SECRET=$($env:MYMESH_OAUTH_SECRET)" }
if ($env:MYMESH_OAUTH_ALLOWED_REDIRECT_URIS) { $EnvVars += "MYMESH_OAUTH_ALLOWED_REDIRECT_URIS=$($env:MYMESH_OAUTH_ALLOWED_REDIRECT_URIS)" }

if ($UseEnvVarsInsteadOfSecrets) {
    $HasICloud = [bool]($env:ICLOUD_USERNAME -and $env:ICLOUD_PASSWORD)
    $HasBark = [bool]($env:BARK_DEVICE_KEY)
    if (-not $HasICloud -and -not $HasBark) {
        Write-Error "指定了 -UseEnvVarsInsteadOfSecrets，但当前终端未设置 (ICLOUD_USERNAME + ICLOUD_PASSWORD) 或 BARK_DEVICE_KEY。"
        exit 1
    }
    if ($HasICloud) {
        $EnvVars += "ICLOUD_USERNAME=$($env:ICLOUD_USERNAME)"
        $EnvVars += "ICLOUD_PASSWORD=$($env:ICLOUD_PASSWORD)"
    }
    if ($HasBark) {
        $EnvVars += "BARK_DEVICE_KEY=$($env:BARK_DEVICE_KEY)"
    }
    if ($env:MYMESH_AUTH_TOKEN) {
        $EnvVars += "MYMESH_AUTH_TOKEN=$($env:MYMESH_AUTH_TOKEN)"
    }
    if ($env:MYMESH_OAUTH_PASSWORD) {
        $EnvVars += "MYMESH_OAUTH_PASSWORD=$($env:MYMESH_OAUTH_PASSWORD)"
    }
}
else {
    # iCloud secrets and MYMESH_CONFIG_JSON can be mounted together; individual env vars
    # (e.g. ICLOUD_USERNAME) take priority over the same fields inside MYMESH_CONFIG_JSON.
    # Pass an empty string (e.g. -ConfigSecret "") to skip mounting a secret.
    $Secrets = @()
    if ($ICloudUsernameSecret -and $ICloudPasswordSecret) {
        $Secrets += "ICLOUD_USERNAME=${ICloudUsernameSecret}:latest"
        $Secrets += "ICLOUD_PASSWORD=${ICloudPasswordSecret}:latest"
    }
    if ($ConfigSecret) {
        $Secrets += "MYMESH_CONFIG_JSON=${ConfigSecret}:latest"
    }

    if ($BarkDeviceKeySecret) {
        $Secrets += "BARK_DEVICE_KEY=${BarkDeviceKeySecret}:latest"
    }
    elseif ($env:BARK_DEVICE_KEY) {
        $EnvVars += "BARK_DEVICE_KEY=$($env:BARK_DEVICE_KEY)"
    }

    if ($AuthTokenSecret) {
        $Secrets += "MYMESH_AUTH_TOKEN=${AuthTokenSecret}:latest"
    }
    elseif ($env:MYMESH_AUTH_TOKEN) {
        $EnvVars += "MYMESH_AUTH_TOKEN=$($env:MYMESH_AUTH_TOKEN)"
    }

    if ($OAuthPasswordSecret) {
        $Secrets += "MYMESH_OAUTH_PASSWORD=${OAuthPasswordSecret}:latest"
    }
    elseif ($env:MYMESH_OAUTH_PASSWORD) {
        $EnvVars += "MYMESH_OAUTH_PASSWORD=$($env:MYMESH_OAUTH_PASSWORD)"
    }

    if ($Secrets.Count -gt 0) {
        $DeployArgs += @("--update-secrets", ($Secrets -join ","))
    }
}

$DeployArgs += @("--set-env-vars", ($EnvVars -join ","))

if ($AllowUnauthenticated) {
    if (-not $AuthTokenSecret -and -not $ConfigSecret -and -not $env:MYMESH_AUTH_TOKEN) {
        Write-Warning "启用了 -AllowUnauthenticated 但未配置 MYMESH_AUTH_TOKEN（或 -AuthTokenSecret），强烈建议配置 Bearer 鉴权保护个人网格接口！"
    }
    $DeployArgs += "--allow-unauthenticated"
}
else {
    Write-Host "提示：当前使用 --no-allow-unauthenticated。若需从 Google Gemini 网页版接入，请改传 -AllowUnauthenticated（将由内置 OAuth 2.1 + Bearer 鉴权层保护）。" -ForegroundColor Yellow
    $DeployArgs += "--no-allow-unauthenticated"
}

Write-Host "正在部署 MyMesh ($ServiceName) 到 Google Cloud Run (region=$Region)..." -ForegroundColor Cyan
& gcloud @DeployArgs
