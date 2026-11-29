#!/usr/bin/env bash
set -euo pipefail

PROJECT_ID="${PROJECT_ID:-}"
SERVICE_NAME="${SERVICE_NAME:-mymesh-mcp}"
REGION="${REGION:-us-west1}"
TIMEZONE="${DEFAULT_TIMEZONE:-Asia/Shanghai}"
ALLOW_UNAUTH="${ALLOW_UNAUTH:-false}"

# Default to the Secret Manager secret names created in Google Cloud Console
USE_SECRETS="${USE_SECRETS:-true}"
ICLOUD_USERNAME_SECRET="${ICLOUD_USERNAME_SECRET:-icloud-username}"
ICLOUD_PASSWORD_SECRET="${ICLOUD_PASSWORD_SECRET:-icloud-password}"
BARK_DEVICE_KEY_SECRET="${BARK_DEVICE_KEY_SECRET:-bark-device-key}"
AUTH_TOKEN_SECRET="${AUTH_TOKEN_SECRET:-mymesh-auth-token}"
OAUTH_PASSWORD_SECRET="${OAUTH_PASSWORD_SECRET:-}"
CONFIG_SECRET="${CONFIG_SECRET:-mymesh-config-json}"

# Normalize Compute Engine zone (e.g. us-west1-c) -> Cloud Run region (us-west1)
if [[ "${REGION}" =~ ^([a-z]+-[a-z]+[0-9]+)-[a-z]$ ]]; then
  echo "Warning: Cloud Run uses regions rather than zones; normalizing '${REGION}' -> '${BASH_REMATCH[1]}'."
  REGION="${BASH_REMATCH[1]}"
fi

CMD_ARGS=(
  run deploy "${SERVICE_NAME}"
  --source .
  --region "${REGION}"
  --port 8080
  --memory 256Mi
  --cpu 1
  --min-instances 0
  --max-instances 5
  --quiet
)

if [[ -n "${PROJECT_ID}" ]]; then
  CMD_ARGS+=(--project "${PROJECT_ID}")
fi

ENV_VARS="DEFAULT_TIMEZONE=${TIMEZONE}"
if [[ -n "${ICLOUD_CALDAV_URL:-}" ]]; then
  ENV_VARS="${ENV_VARS},ICLOUD_CALDAV_URL=${ICLOUD_CALDAV_URL}"
fi
if [[ -n "${ICLOUD_FAMILY_CALENDAR:-}" ]]; then
  ENV_VARS="${ENV_VARS},ICLOUD_FAMILY_CALENDAR=${ICLOUD_FAMILY_CALENDAR}"
fi
if [[ -n "${BARK_SERVER_URL:-}" ]]; then
  ENV_VARS="${ENV_VARS},BARK_SERVER_URL=${BARK_SERVER_URL}"
fi
if [[ -n "${BARK_DEFAULT_TITLE:-}" ]]; then
  ENV_VARS="${ENV_VARS},BARK_DEFAULT_TITLE=${BARK_DEFAULT_TITLE}"
fi
if [[ -n "${BARK_DEFAULT_GROUP:-}" ]]; then
  ENV_VARS="${ENV_VARS},BARK_DEFAULT_GROUP=${BARK_DEFAULT_GROUP}"
fi
if [[ -n "${MYMESH_PUBLIC_URL:-}" ]]; then
  ENV_VARS="${ENV_VARS},MYMESH_PUBLIC_URL=${MYMESH_PUBLIC_URL}"
fi
if [[ -n "${MYMESH_OAUTH_ENABLED:-}" ]]; then
  ENV_VARS="${ENV_VARS},MYMESH_OAUTH_ENABLED=${MYMESH_OAUTH_ENABLED}"
fi
if [[ -n "${MYMESH_OAUTH_CLIENT_ID:-}" ]]; then
  ENV_VARS="${ENV_VARS},MYMESH_OAUTH_CLIENT_ID=${MYMESH_OAUTH_CLIENT_ID}"
fi
if [[ -n "${MYMESH_OAUTH_CLIENT_SECRET:-}" ]]; then
  ENV_VARS="${ENV_VARS},MYMESH_OAUTH_CLIENT_SECRET=${MYMESH_OAUTH_CLIENT_SECRET}"
fi
if [[ -n "${MYMESH_OAUTH_SECRET:-}" ]]; then
  ENV_VARS="${ENV_VARS},MYMESH_OAUTH_SECRET=${MYMESH_OAUTH_SECRET}"
fi
if [[ -n "${MYMESH_OAUTH_ALLOWED_REDIRECT_URIS:-}" ]]; then
  ENV_VARS="${ENV_VARS},MYMESH_OAUTH_ALLOWED_REDIRECT_URIS=${MYMESH_OAUTH_ALLOWED_REDIRECT_URIS}"
fi

if [[ "${USE_SECRETS}" == "true" ]]; then
  # iCloud secrets and MYMESH_CONFIG_JSON can be mounted together; individual env vars
  # (e.g. ICLOUD_USERNAME) take priority over the same fields inside MYMESH_CONFIG_JSON.
  # Set any *_SECRET variable to an empty string to skip mounting it.
  SECRETS=()
  if [[ -n "${ICLOUD_USERNAME_SECRET}" && -n "${ICLOUD_PASSWORD_SECRET}" ]]; then
    SECRETS+=("ICLOUD_USERNAME=${ICLOUD_USERNAME_SECRET}:latest" "ICLOUD_PASSWORD=${ICLOUD_PASSWORD_SECRET}:latest")
  fi
  if [[ -n "${CONFIG_SECRET}" ]]; then
    SECRETS+=("MYMESH_CONFIG_JSON=${CONFIG_SECRET}:latest")
  fi

  if [[ -n "${BARK_DEVICE_KEY_SECRET}" ]]; then
    SECRETS+=("BARK_DEVICE_KEY=${BARK_DEVICE_KEY_SECRET}:latest")
  elif [[ -n "${BARK_DEVICE_KEY:-}" ]]; then
    ENV_VARS="${ENV_VARS},BARK_DEVICE_KEY=${BARK_DEVICE_KEY}"
  fi

  if [[ -n "${AUTH_TOKEN_SECRET}" ]]; then
    SECRETS+=("MYMESH_AUTH_TOKEN=${AUTH_TOKEN_SECRET}:latest")
  elif [[ -n "${MYMESH_AUTH_TOKEN:-}" ]]; then
    ENV_VARS="${ENV_VARS},MYMESH_AUTH_TOKEN=${MYMESH_AUTH_TOKEN}"
  fi

  if [[ -n "${OAUTH_PASSWORD_SECRET}" ]]; then
    SECRETS+=("MYMESH_OAUTH_PASSWORD=${OAUTH_PASSWORD_SECRET}:latest")
  elif [[ -n "${MYMESH_OAUTH_PASSWORD:-}" ]]; then
    ENV_VARS="${ENV_VARS},MYMESH_OAUTH_PASSWORD=${MYMESH_OAUTH_PASSWORD}"
  fi

  if (( ${#SECRETS[@]} > 0 )); then
    CMD_ARGS+=(--update-secrets "$(IFS=,; echo "${SECRETS[*]}")")
  fi
else
  HAS_ICLOUD="false"
  if [[ -n "${ICLOUD_USERNAME:-}" && -n "${ICLOUD_PASSWORD:-}" ]]; then
    HAS_ICLOUD="true"
    ENV_VARS="${ENV_VARS},ICLOUD_USERNAME=${ICLOUD_USERNAME},ICLOUD_PASSWORD=${ICLOUD_PASSWORD}"
  fi
  HAS_BARK="false"
  if [[ -n "${BARK_DEVICE_KEY:-}" ]]; then
    HAS_BARK="true"
    ENV_VARS="${ENV_VARS},BARK_DEVICE_KEY=${BARK_DEVICE_KEY}"
  fi
  if [[ "${HAS_ICLOUD}" != "true" && "${HAS_BARK}" != "true" ]]; then
    echo "Error: USE_SECRETS=false requires (ICLOUD_USERNAME and ICLOUD_PASSWORD) or BARK_DEVICE_KEY env vars."
    exit 1
  fi
  if [[ -n "${MYMESH_AUTH_TOKEN:-}" ]]; then
    ENV_VARS="${ENV_VARS},MYMESH_AUTH_TOKEN=${MYMESH_AUTH_TOKEN}"
  fi
  if [[ -n "${MYMESH_OAUTH_PASSWORD:-}" ]]; then
    ENV_VARS="${ENV_VARS},MYMESH_OAUTH_PASSWORD=${MYMESH_OAUTH_PASSWORD}"
  fi
fi

CMD_ARGS+=(--set-env-vars "${ENV_VARS}")

if [[ "${ALLOW_UNAUTH}" == "true" ]]; then
  CMD_ARGS+=(--allow-unauthenticated)
else
  echo "Note: Deploying with --no-allow-unauthenticated. To connect from Google Gemini Web, pass ALLOW_UNAUTH=true (protected by built-in OAuth 2.1 + Bearer auth)."
  CMD_ARGS+=(--no-allow-unauthenticated)
fi

echo "Deploying MyMesh (${SERVICE_NAME}) to Google Cloud Run (region=${REGION})..."
gcloud "${CMD_ARGS[@]}"
