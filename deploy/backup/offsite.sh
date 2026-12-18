#!/usr/bin/env bash
# Off-site copy of the LiveChat data, run on the host by its scheduler (every 6 h).
#
#   offsite.sh --data <dir> --rclone-config <file> --remote <name> [--container <name>] [--drill]
#
# <dir> is the folder mounted on /app/data in the server container: it holds the
# snapshots the server writes in backups/ (BACKUP_DIR=/app/data/backups) and the
# media in media/. rclone runs in its own container: nothing to install on the host.
#
# 1. copies the snapshots to <remote>:livechat/db and deletes there those older
#    than 30 days;
# 2. mirrors media/ to <remote>:livechat/media, keeping deleted or replaced files
#    in <remote>:livechat/media-deleted/<date>;
# 3. checks the newest snapshot against its copy;
# 4. once a week (or with --drill): downloads that snapshot back from the remote,
#    starts the image of the running server on it (127.0.0.1:3002, no Discord)
#    and waits for /health to report "db":"ok";
# 5. touches backups/offsite-ok, only when every step succeeded.
#
# Any failure exits non-zero and leaves offsite-ok as it was: the server sees the
# marker age, /health turns backup to "stale" and the outside probe raises the
# alert. The rclone configuration (credentials of the remote) is created once by
# the user on the host, mode 600, and is only mounted read-only, never printed.
set -euo pipefail

RCLONE_IMAGE="${RCLONE_IMAGE:-rclone/rclone:1.68.2}"
DRILL_PORT="${DRILL_PORT:-3002}"
DRILL_TRIES="${DRILL_TRIES:-60}"
DRILL_WAIT="${DRILL_WAIT:-2}"
DRILL_EVERY_DAYS=7
DB_RETENTION=30d
SNAPSHOT_PATTERN='^livechat-[0-9]{8}-[0-9]{6}\.sqlite$'

DATA=''
RCLONE_CONFIG=''
REMOTE=''
CONTAINER='LiveChat'
FORCE_DRILL=0

usage() {
  echo "usage: offsite.sh --data <dir> --rclone-config <file> --remote <name> [--container <name>] [--drill]" >&2
  exit 2
}

fail() {
  echo "OFFSITE FAILED: $*" >&2
  exit 1
}

log() {
  echo "offsite: $*"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --data) DATA="${2:-}"; shift 2 ;;
    --rclone-config) RCLONE_CONFIG="${2:-}"; shift 2 ;;
    --remote) REMOTE="${2:-}"; shift 2 ;;
    --container) CONTAINER="${2:-}"; shift 2 ;;
    --drill) FORCE_DRILL=1; shift ;;
    *) usage ;;
  esac
done
[ -n "$DATA" ] && [ -n "$RCLONE_CONFIG" ] && [ -n "$REMOTE" ] || usage
[[ "$REMOTE" =~ ^[A-Za-z0-9_-]+$ ]] || fail "invalid remote name"
[[ "$CONTAINER" =~ ^[A-Za-z0-9_.-]+$ ]] || fail "invalid container name"
[ -d "$DATA/backups" ] || fail "no backups folder in the data folder"
[ -d "$DATA/media" ] || fail "no media folder in the data folder"
[ -f "$RCLONE_CONFIG" ] || fail "rclone configuration not found"

WORK="$(mktemp -d)"
DRILL_NAME="$CONTAINER-drill"
DRILL_STARTED=0
cleanup() {
  if [ "$DRILL_STARTED" = 1 ]; then docker rm -f "$DRILL_NAME" >/dev/null 2>&1 || true; fi
  rm -rf "$WORK"
}
trap cleanup EXIT

rclone() {
  docker run --rm \
    -v "$RCLONE_CONFIG:/config/rclone/rclone.conf:ro" \
    -v "$DATA:/data:ro" \
    -v "$WORK:/work" \
    "$RCLONE_IMAGE" "$@"
}

LATEST="$(ls -1 "$DATA/backups" | grep -E "$SNAPSHOT_PATTERN" | sort | tail -n 1 || true)"
[ -n "$LATEST" ] || fail "no snapshot in the backups folder"

log "copying the snapshots"
rclone copy /data/backups "$REMOTE:livechat/db" --include 'livechat-*.sqlite' \
  || fail "copy of the snapshots"
rclone delete "$REMOTE:livechat/db" --min-age "$DB_RETENTION" --include 'livechat-*.sqlite' \
  || fail "removal of the old snapshots"

log "mirroring the media"
STAMP="$(date -u +%Y%m%d-%H%M%S)"
rclone sync /data/media "$REMOTE:livechat/media" --backup-dir "$REMOTE:livechat/media-deleted/$STAMP" \
  || fail "copy of the media"

log "checking $LATEST"
rclone check /data/backups "$REMOTE:livechat/db" --one-way --include "$LATEST" \
  || fail "the copy of $LATEST differs"

DRILL_STAMP="$DATA/backups/.last-drill"
drill_due() {
  [ "$FORCE_DRILL" = 1 ] && return 0
  [ -f "$DRILL_STAMP" ] || return 0
  [ -n "$(find "$DRILL_STAMP" -mtime +"$((DRILL_EVERY_DAYS - 1))" -print)" ]
}

if drill_due; then
  log "restore drill on $LATEST, downloaded from the remote"
  mkdir -p "$WORK/restore/media"
  rclone copy "$REMOTE:livechat/db/$LATEST" /work/restore || fail "download of $LATEST"
  [ -f "$WORK/restore/$LATEST" ] || fail "$LATEST missing after the download"
  chown -R 10001:10001 "$WORK/restore"
  IMAGE="$(docker inspect --format '{{.Config.Image}}' "$CONTAINER")" || fail "image of $CONTAINER"
  docker rm -f "$DRILL_NAME" >/dev/null 2>&1 || true
  DRILL_STARTED=1
  docker run -d --name "$DRILL_NAME" -p "127.0.0.1:$DRILL_PORT:3000" \
    -v "$WORK/restore:/app/data" \
    -e "API_URL=http://127.0.0.1:$DRILL_PORT" \
    -e "DATABASE_URL=sqlite:///app/data/$LATEST" \
    -e "MEDIA_STORAGE_DIR=/app/data/media" \
    "$IMAGE" >/dev/null || fail "start of the drill container"
  healthy=0
  for _ in $(seq 1 "$DRILL_TRIES"); do
    if curl -fsS --max-time 5 "http://127.0.0.1:$DRILL_PORT/health" 2>/dev/null | grep -q '"db":"ok"'; then
      healthy=1
      break
    fi
    sleep "$DRILL_WAIT"
  done
  docker rm -f "$DRILL_NAME" >/dev/null 2>&1 || true
  DRILL_STARTED=0
  [ "$healthy" = 1 ] || fail "the restored snapshot did not start: /health never reported db ok"
  touch "$DRILL_STAMP"
  log "restore drill ok"
fi

touch "$DATA/backups/offsite-ok"
log "done: $LATEST is off-site"
