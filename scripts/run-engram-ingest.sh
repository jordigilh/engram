#!/usr/bin/env bash
# Credential wrapper for the native ingestion service (issue #273 / G5).
#
# Sources the deployment's config.env, then fills the provider tokens the
# issue pollers read from the environment:
#   GITHUB_TOKEN  <- GH_TOKEN / GITHUB_TOKEN already set, else `gh auth token`
#   JIRA_API_TOKEN <- JIRA_API_TOKEN already set, else the macOS keychain item
#                    named by JIRA_KEYCHAIN_ACCOUNT / JIRA_KEYCHAIN_SERVICE
#
# `set -a` is required: config.env is plain KEY=value, not `export KEY=...`.
# Tokens are placed only in this process's environment. They are never written
# to a plist, a log, or the repository (AC-6 / SC-7 / ASVS 2.6.3).
set -u

ENGRAM_HOME="${ENGRAM_HOME:-$HOME/.engram}"

if [ -r "$ENGRAM_HOME/config.env" ]; then
    set -a
    # shellcheck disable=SC1091
    . "$ENGRAM_HOME/config.env"
    set +a
fi

if [ -z "${GITHUB_TOKEN:-}" ] && [ -z "${GH_TOKEN:-}" ] && command -v gh >/dev/null 2>&1; then
    token="$(gh auth token 2>/dev/null || true)"
    if [ -n "$token" ]; then
        export GITHUB_TOKEN="$token"
    fi
fi

if [ -z "${JIRA_API_TOKEN:-}" ] && command -v security >/dev/null 2>&1; then
    account="${JIRA_KEYCHAIN_ACCOUNT:-jira-cli}"
    service="${JIRA_KEYCHAIN_SERVICE:-jira-cloud-api-token}"
    PROJECT=""
    CONFIG_ARG=""
    previous=""
    for argument in "$@"; do
        if [ "$previous" = "--project" ]; then
            PROJECT="$argument"
        elif [ "$previous" = "--config" ]; then
            CONFIG_ARG="$argument"
        fi
        previous="$argument"
    done
    # A project may override the keychain item names in projects.toml
    # (`[projects.<p>.jira] keychain_account/keychain_service`). Read them so
    # a deployment that does not use the default item still starts with a
    # token. The file is local; no value is printed.
    CONFIG_FILE="${CONFIG_ARG:-${ENGRAM_PROJECTS_CONFIG:-$ENGRAM_HOME/projects.toml}}"
    if [ -n "$PROJECT" ] && [ -r "$CONFIG_FILE" ]; then
        keychain="$(PROJECT="$PROJECT" CONFIG_FILE="$CONFIG_FILE" python3 - <<'PY' 2>/dev/null || true
import os, tomllib
with open(os.environ["CONFIG_FILE"], "rb") as handle:
    document = tomllib.load(handle)
project = document.get("projects", {}).get(os.environ["PROJECT"], {})
defaults = document.get("defaults", {})
jira = {**(defaults.get("jira") or {}), **(project.get("jira") or {})}
account = jira.get("keychain_account") or project.get("keychain_account") or "jira-cli"
service = jira.get("keychain_service") or project.get("keychain_service") or "jira-cloud-api-token"
print(f"{account}|{service}")
PY
)"
        if [ -n "$keychain" ]; then
            account="${keychain%%|*}"
            service="${keychain#*|}"
        fi
    fi
    token="$(security find-generic-password -a "$account" -s "$service" -w 2>/dev/null || true)"
    if [ -n "$token" ]; then
        export JIRA_API_TOKEN="$token"
    fi
fi

exec "$ENGRAM_HOME/bin/engram-ingest" "$@"
