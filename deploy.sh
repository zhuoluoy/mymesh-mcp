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
AUTH_TOKEN_SECRET="${AUTH_TOKEN_SECRET:-}"
CONFIG_SECRET="${CONFIG_SECRET:-}"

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

if [[ "${USE_SECRETS}" == "true" ]]; then
  if [[ -n "${CONFIG_SECRET}" ]]; then
    SECRETS="MYMESH_CONFIG_JSON=${CONFIG_SECRET}:latest"
  else
    SECRETS="ICLOUD_USERNAME=${ICLOUD_USERNAME_SECRET}:latest,ICLOUD_PASSWORD=${ICLOUD_PASSWORD_SECRET}:latest"
  fi

  if [[ -n "${AUTH_TOKEN_SECRET}" ]]; then
    SECRETS="${SECRETS},MYMESH_AUTH_TOKEN=${AUTH_TOKEN_SECRET}:latest"
  elif [[ -n "${MYMESH_AUTH_TOKEN:-}" ]]; then
    ENV_VARS="${ENV_VARS},MYMESH_AUTH_TOKEN=${MYMESH_AUTH_TOKEN}"
  fi

  CMD_ARGS+=(--update-secrets "${SECRETS}")
else
  if [[ -z "${ICLOUD_USERNAME:-}" || -z "${ICLOUD_PASSWORD:-}" ]]; then
    echo "Error: USE_SECRETS=false requires ICLOUD_USERNAME and ICLOUD_PASSWORD env vars."
    exit 1
  fi
  ENV_VARS="${ENV_VARS},ICLOUD_USERNAME=${ICLOUD_USERNAME},ICLOUD_PASSWORD=${ICLOUD_PASSWORD}"
  if [[ -n "${MYMESH_AUTH_TOKEN:-}" ]]; then
    ENV_VARS="${ENV_VARS},MYMESH_AUTH_TOKEN=${MYMESH_AUTH_TOKEN}"
  fi
fi

CMD_ARGS+=(--set-env-vars "${ENV_VARS}")

if [[ "${ALLOW_UNAUTH}" == "true" ]]; then
  CMD_ARGS+=(--allow-unauthenticated)
else
  CMD_ARGS+=(--no-allow-unauthenticated)
fi

echo "Deploying MyMesh (${SERVICE_NAME}) to Google Cloud Run (region=${REGION})..."
gcloud "${CMD_ARGS[@]}"
