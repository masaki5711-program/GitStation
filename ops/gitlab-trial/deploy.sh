#!/usr/bin/env bash
# Deploy GitStation to the PFS trial server. Run by the GitLab job
# deploy:pfs-trial on the project's own shell runner, as the runner user
# gitstation-ci (docker group). ops/gitlab-trial/README.md, runbook
# gitlab-trial-deploy.
#
#   IMAGE_TAG=<commit short sha> bash ops/gitlab-trial/deploy.sh
#
# The image gitstation/forge:$IMAGE_TAG must exist on this host (job
# build:image). Steps: preflight (image, .env, secrets, directories, port,
# bootstrap version — nothing is stopped before all of it passes) → install
# this commit's compose.yml and forge.toml into /srv/gitstation → start the
# database → pg_dump backup (newest 10 kept) → stop serve and worker →
# database bootstrap when missing or older than this commit's
# (ops/db/bootstrap) → forge db migrate → register and verify every kid of
# the agent signing key file (plan 16 A5) → start serve and worker and wait
# until /readyz answers → append deployed.log.
#
# Never `down -v`, never removes a volume or a backup of this run. Any
# failure (or SIGINT / SIGTERM, e.g. a cancelled job) after the stop runs
# on_failure: when this run applied no migration it starts the previous
# image again; when it did, the previous binary would refuse the newer
# schema (FG-DB-0004 db_ahead), so it leaves things as they are and says
# to fix forward or restore the database (runbook "DB を戻す"). A SIGKILL
# cannot be trapped: then check `docker compose ps` by hand.
#
# The deploy directory and the number of backups are fixed here on
# purpose: pipeline variables must not redirect a deploy.
set -Eeuo pipefail

: "${IMAGE_TAG:?IMAGE_TAG is required (the commit short sha built by build:image)}"
DEPLOY_DIR=/srv/gitstation
PROJECT=gitstation-trial
KEEP_BACKUPS=10
SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENV_FILE="$DEPLOY_DIR/.env"
IMAGE="gitstation/forge:$IMAGE_TAG"
DB_CONTAINER="$PROJECT-db"
SERVE_CONTAINER="$PROJECT-serve"
BOOTSTRAP="$SRC/ops/db/bootstrap"

log() { printf '[deploy %s] %s\n' "$(date -u +%H:%M:%S)" "$*"; }
die() { log "ERROR: $*"; exit 1; }

compose() { # <tag> <args…>
  local tag="$1"; shift
  IMAGE_TAG="$tag" docker compose -p "$PROJECT" --project-directory "$DEPLOY_DIR" \
    --env-file "$ENV_FILE" -f "$DEPLOY_DIR/compose.yml" "$@"
}

# psql as the superuser through the container's local socket (no password).
psql_su() { # <database> <psql args…>
  local db="$1"; shift
  docker exec -i -u postgres "$DB_CONTAINER" psql -X -q -v ON_ERROR_STOP=1 -d "$db" "$@"
}

owner_only() { # <path>: owned by me, no group / other bits
  [ -O "$1" ] && [ $(( 8#$(stat -c %a "$1") & 8#077 )) -eq 0 ]
}

# Rows of forge._sqlx_migrations (0 before the first migration). A change
# across the migrate step means the schema moved on in this run.
# Fails (non-zero, nothing printed) when the database does not answer or
# answers something else than expected: never a silent 0.
migrations_applied() {
  local exists n
  exists="$(psql_su forge -tAc "SELECT to_regclass('forge._sqlx_migrations') IS NOT NULL")" || return 1
  case "$exists" in
    t) n="$(psql_su forge -tAc 'SELECT count(*) FROM forge._sqlx_migrations')" || return 1 ;;
    f) n=0 ;;
    *) return 1 ;;
  esac
  [[ "$n" =~ ^[0-9]+$ ]] || return 1
  printf '%s\n' "$n"
}

# ── 0. preflight (nothing changes before all of it passes) ──
[ "$KEEP_BACKUPS" -ge 1 ] || die "KEEP_BACKUPS must be at least 1"
docker image inspect "$IMAGE" >/dev/null 2>&1 \
  || die "image $IMAGE not found on this host — run build:image of this pipeline first (README 前の版に戻す)"
[ -r "$ENV_FILE" ] || die "$ENV_FILE is missing — run setup-server.sh as root (README 手順 2)"
owner_only "$ENV_FILE" || die "$ENV_FILE must be owned by $(id -un) with mode 600"
if grep -v '^[[:space:]]*#' "$ENV_FILE" | grep -q '<'; then die "$ENV_FILE still has <placeholders> (README 手順 2)"; fi
for d in "$DEPLOY_DIR/secrets" "$DEPLOY_DIR/secrets-privileged" "$DEPLOY_DIR/backups"; do
  if ! { [ -d "$d" ] && owner_only "$d"; }; then
    die "$d must be a directory owned by $(id -un) with mode 700 (setup-server.sh)"
  fi
done
REPOS="$DEPLOY_DIR/data/repositories"
if ! { [ -d "$REPOS" ] && [ -O "$REPOS" ] && [ -w "$REPOS" ]; }; then
  die "$REPOS must exist and be owned by $(id -un) (setup-server.sh)"
fi
for f in secrets/db-app.pw secrets/cursor-keys secrets/audit-seal-keys secrets/web-session-keys \
         secrets/ci-secret-keys secrets/webhook-secret-keys secrets/oidc-client-secret secrets/act-as-hmac-keys \
         secrets/agent-signing-keys \
         secrets-privileged/db-migrate.pw secrets-privileged/db-maint.pw secrets-privileged/pg-superuser.pw; do
  [ -s "$DEPLOY_DIR/$f" ] || die "secret $DEPLOY_DIR/$f is missing or empty (setup-server.sh; oidc-client-secret: README 手順 3)"
  owner_only "$DEPLOY_DIR/$f" || die "secret $DEPLOY_DIR/$f must be owned by $(id -un) with mode 600 (setup-server.sh)"
done
# The forge-deploy key: required only when this commit's forge.toml enables
# [deploy] with it (forge refuses to deploy without it, FG-DEPLOY-0008).
DEPLOY_KEY=secrets/deploy-ssh-key
if grep -Eq '^ssh_key_file = "/run/forge/secrets/deploy-ssh-key"' "$SRC/ops/gitlab-trial/forge.toml"; then
  [ -s "$DEPLOY_DIR/$DEPLOY_KEY" ] \
    || die "secret $DEPLOY_DIR/$DEPLOY_KEY is missing: forge.toml enables [deploy] — re-run setup-server.sh as root (README 「この版からの更新」)"
  owner_only "$DEPLOY_DIR/$DEPLOY_KEY" || die "secret $DEPLOY_DIR/$DEPLOY_KEY must be owned by $(id -un) with mode 600 (setup-server.sh)"
elif [ ! -s "$DEPLOY_DIR/$DEPLOY_KEY" ]; then
  log "WARNING: no $DEPLOY_DIR/$DEPLOY_KEY ([deploy] is not enabled in forge.toml; setup-server.sh creates it)"
fi
# The agent signing key file: `<kid> <64 hex>` lines (read with grep -q:
# nothing of it is printed). Step 6b registers its kids.
AGENT_KEYS="$DEPLOY_DIR/secrets/agent-signing-keys"
grep -Eq '^[[:space:]]*[1-9][0-9]{0,4}[[:space:]]+[0-9a-f]{64}[[:space:]]*$' "$AGENT_KEYS" \
  || die "secret $AGENT_KEYS has no '<kid> <64 hex>' line (setup-server.sh generates it; runbook agent-signing-key)"
# The role passwords go into SQL at the bootstrap: hex only (setup-server.sh generates them).
for f in secrets/db-app.pw secrets-privileged/db-migrate.pw secrets-privileged/db-maint.pw; do
  grep -Eqx '[0-9a-f]{32,128}' "$DEPLOY_DIR/$f" || die "$f must be one line of hex (setup-server.sh generates it)"
done
[ -f "$BOOTSTRAP/03-database-objects.sql" ] || die "$BOOTSTRAP is missing from this checkout"
SHIPPED="$(sed -n 's/.*bootstrap_log (bootstrap_version) VALUES (\([0-9][0-9]*\)).*/\1/p' "$BOOTSTRAP/03-database-objects.sql" | tail -n 1)"
[ -n "$SHIPPED" ] || die "cannot read the bootstrap version of $BOOTSTRAP/03-database-objects.sql"

# The published address: a real LAN address (never every interface) and a
# port that is free or already ours.
# shellcheck disable=SC1090 # the server's own .env (checked above: owner-only)
PUBLISH_ADDR="$(set -a; . "$ENV_FILE"; printf '%s' "${PUBLISH_ADDR:-}")"
# shellcheck disable=SC1090
PUBLISH_PORT="$(set -a; . "$ENV_FILE"; printf '%s' "${PUBLISH_PORT:-3306}")"
case "$PUBLISH_ADDR" in
  ""|0.0.0.0|::|"[::]") die "PUBLISH_ADDR in $ENV_FILE must be the server's LAN address, not '${PUBLISH_ADDR}' (every interface)" ;;
esac
[[ "$PUBLISH_PORT" =~ ^[0-9]{1,5}$ ]] || die "PUBLISH_PORT in $ENV_FILE is not a port number"
PUBLISH="$PUBLISH_ADDR:$PUBLISH_PORT"
ours="$(docker port "$SERVE_CONTAINER" 8080/tcp 2>/dev/null || true)"
if command -v ss >/dev/null 2>&1; then
  if [ -n "$(ss -ltnH "sport = :$PUBLISH_PORT" 2>/dev/null)" ] && ! printf '%s\n' "$ours" | grep -qxF "$PUBLISH"; then
    die "port $PUBLISH_PORT is already in use by something other than $SERVE_CONTAINER (ss -ltnp)"
  fi
else
  log "WARNING: ss not found, the port check is skipped"
fi

PREV_TAG="$(docker inspect -f '{{.Config.Image}}' "$SERVE_CONTAINER" 2>/dev/null | sed 's/.*://' || true)"
log "deploying $IMAGE_TAG (running now: ${PREV_TAG:-none}) to project $PROJECT in $DEPLOY_DIR"

# ── 1. this commit's compose.yml and forge.toml, validated before they replace the old ones ──
cp "$SRC/ops/gitlab-trial/compose.yml" "$DEPLOY_DIR/compose.yml.new"
cp "$SRC/ops/gitlab-trial/forge.toml" "$DEPLOY_DIR/forge.toml.new"
chmod 640 "$DEPLOY_DIR/compose.yml.new" "$DEPLOY_DIR/forge.toml.new"
IMAGE_TAG="$IMAGE_TAG" docker compose -p "$PROJECT" --project-directory "$DEPLOY_DIR" --env-file "$ENV_FILE" \
  -f "$DEPLOY_DIR/compose.yml.new" config -q \
  || die "compose.yml of this commit does not validate against $ENV_FILE (a new required variable?)"
mv -f "$DEPLOY_DIR/compose.yml.new" "$DEPLOY_DIR/compose.yml"
mv -f "$DEPLOY_DIR/forge.toml.new" "$DEPLOY_DIR/forge.toml"

# ── 2. the database ──
log "database"
compose "$IMAGE_TAG" up -d --wait --wait-timeout 180 db
DB_EXISTS="$(psql_su postgres -tAc "SELECT 1 FROM pg_catalog.pg_database WHERE datname = 'forge'")"

# ── 3. backup of this run (custom format, pg_restore). Newest $KEEP_BACKUPS kept. ──
BACKUP=""
if [ "$DB_EXISTS" = "1" ]; then
  BACKUP="$DEPLOY_DIR/backups/pre-deploy-$(date -u +%Y%m%d%H%M%S)-$IMAGE_TAG.dump"
  log "backup → $BACKUP"
  if ! ( umask 077; docker exec -u postgres "$DB_CONTAINER" pg_dump -Fc -d forge > "$BACKUP.partial" ) \
     || [ ! -s "$BACKUP.partial" ]; then
    rm -f "$BACKUP.partial"
    die "the backup failed (nothing was stopped)"
  fi
  mv -f "$BACKUP.partial" "$BACKUP"
  # shellcheck disable=SC2012 # names are ours: pre-deploy-<UTC>-<sha>.dump
  ls -1t "$DEPLOY_DIR"/backups/pre-deploy-*.dump 2>/dev/null | tail -n +"$((KEEP_BACKUPS + 1))" | xargs -r rm -f
else
  log "no database 'forge' yet: first deploy, nothing to back up"
fi
APPLIED_BEFORE=0
if [ "$DB_EXISTS" = "1" ]; then
  APPLIED_BEFORE="$(migrations_applied)" \
    || die "cannot count the applied migrations of database 'forge' (nothing was stopped)"
fi

# From here on every exit (die, a failed command, a signal) goes through
# on_failure until the deploy is done.
DONE=0
on_failure() {
  local code=$?
  trap - EXIT INT TERM
  [ "$DONE" = 1 ] && exit "$code"
  [ "$code" -eq 0 ] && code=1
  log "FAILED (exit $code)"
  compose "$IMAGE_TAG" ps -a || true
  compose "$IMAGE_TAG" logs --no-color --tail 80 serve worker migrate maint || true
  local after
  after="$(migrations_applied 2>/dev/null)" || after=unknown
  if [ -z "$PREV_TAG" ] || [ "$PREV_TAG" = "$IMAGE_TAG" ]; then
    log "no previous version to start (backup of this run: ${BACKUP:-none}; migrations $APPLIED_BEFORE → $after)"
  elif [ "$after" = unknown ]; then
    log "cannot tell whether this run applied a migration (the database did not answer the count; before: $APPLIED_BEFORE): nothing is restarted, since the previous version $PREV_TAG may refuse a newer schema (FG-DB-0004 db_ahead)."
    log "Check the database (docker compose ps db; SELECT count(*) FROM forge._sqlx_migrations), then start $PREV_TAG or fix forward: runbook gitlab-trial-deploy (backup of this run: ${BACKUP:-none})."
  elif [ "$after" != "$APPLIED_BEFORE" ]; then
    log "this run changed the schema (migrations $APPLIED_BEFORE → $after): the previous version $PREV_TAG would refuse it (FG-DB-0004 db_ahead), so nothing is restarted."
    log "Fix forward (deploy a fixed commit) or restore the database: runbook gitlab-trial-deploy 「DB を戻す」 (backup of this run: ${BACKUP:-none})."
  elif docker image inspect "gitstation/forge:$PREV_TAG" >/dev/null 2>&1; then
    log "no migration applied in this run: starting the previous version $PREV_TAG again"
    compose "$PREV_TAG" up -d --wait --wait-timeout 180 serve worker \
      || log "the previous version did not become healthy — runbook gitlab-trial-deploy"
  else
    log "the previous image gitstation/forge:$PREV_TAG is gone: rebuild it (its pipeline's build:image) and deploy it"
  fi
  exit "$code"
}
trap on_failure EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ── 4. stop the old version (no forge process during bootstrap / migrate) ──
log "stop serve worker"
compose "$IMAGE_TAG" stop serve worker

# ── 5. bootstrap (ADR-0018 §1, runbook db-bootstrap): first deploy, or a newer 03 ──
if [ "$DB_EXISTS" != "1" ]; then
  log "bootstrap (first deploy): roles, passwords, database, objects v$SHIPPED"
  psql_su postgres -f - < "$BOOTSTRAP/01-cluster-roles.sql"
  # Passwords on stdin, never in argv or this log (hex only: checked above).
  {
    printf 'SET search_path = pg_catalog, pg_temp;\n'
    printf "ALTER ROLE forge_app PASSWORD '%s';\n" "$(head -n 1 "$DEPLOY_DIR/secrets/db-app.pw")"
    printf "ALTER ROLE forge_migrator PASSWORD '%s';\n" "$(head -n 1 "$DEPLOY_DIR/secrets-privileged/db-migrate.pw")"
    printf "ALTER ROLE forge_maint PASSWORD '%s';\n" "$(head -n 1 "$DEPLOY_DIR/secrets-privileged/db-maint.pw")"
  } | psql_su postgres -f -
  psql_su postgres -v dbname=forge -f - < "$BOOTSTRAP/02-create-database.sql"
  psql_su forge -f - < "$BOOTSTRAP/03-database-objects.sql"
else
  CURRENT=0
  # A first deploy that stopped inside 03 leaves the database without the log.
  if [ "$(psql_su forge -tAc "SELECT to_regclass('forge_audit.bootstrap_log') IS NOT NULL")" = "t" ]; then
    CURRENT="$(psql_su forge -tAc 'SELECT coalesce(max(bootstrap_version), 0) FROM forge_audit.bootstrap_log')"
  fi
  if [ "$CURRENT" -lt "$SHIPPED" ]; then
    log "bootstrap update v$CURRENT → v$SHIPPED (01 and 03 are re-runnable)"
    psql_su postgres -f - < "$BOOTSTRAP/01-cluster-roles.sql"
    psql_su forge -f - < "$BOOTSTRAP/03-database-objects.sql"
  else
    log "bootstrap v$CURRENT is current"
  fi
fi

# ── 6. migrate (forge_migrator, only the migrate service sees its password) ──
log "migrate"
compose "$IMAGE_TAG" --profile ops run --rm migrate

# ── 6b. the agent marketplace's signing keys (plan 16 A5, runbook agent-signing-key) ──
# `forge admin agent-key register` in the one-shot maint service, for every
# kid of the key file: idempotent and verified by forge itself (a kid
# registered with the file's public key: no change; registered with another
# key, revoked, or the signing kid retired: FG-AGENT-0014 and a non-zero
# exit; otherwise it registers and reads the row back; a concurrent register
# of the same key counts as done). Before the cutover, so a refused key
# fails the job before the new version is live (on_failure as for a failed
# migrate). Only the kid numbers are read from the file (digits only).
KIDS="$(sed -n 's/^[[:space:]]*\([1-9][0-9]\{0,4\}\)[[:space:]].*/\1/p' "$AGENT_KEYS")"
[ -n "$KIDS" ] || die "no kid in $AGENT_KEYS (runbook agent-signing-key)"
for kid in $KIDS; do
  log "agent signing key kid $kid"
  compose "$IMAGE_TAG" --profile ops run --rm maint admin agent-key register --kid "$kid" \
    || die "agent signing key kid $kid is not registered with the key file's public key (FG-AGENT-0014 in the line above; runbook agent-signing-key)"
done
log "agent signing keys registered and verified"

# ── 7. the new version ──
log "start serve worker"
compose "$IMAGE_TAG" up -d --wait --wait-timeout 240 serve worker

# ── 8. smoke (read-only): ready inside the container, and on the published address ──
ready=""
for _ in $(seq 1 30); do
  if docker exec "$SERVE_CONTAINER" curl -fsS -o /dev/null --max-time 5 http://127.0.0.1:8080/readyz; then ready=1; break; fi
  sleep 3
done
[ -n "$ready" ] || die "/readyz did not answer 200 within 90 s"
if command -v curl >/dev/null 2>&1; then
  curl -fsS -o /dev/null --max-time 5 "http://$PUBLISH/healthz" \
    || die "http://$PUBLISH/healthz is not reachable from this host (PUBLISH_ADDR / firewall)"
fi

DONE=1
trap - EXIT INT TERM
printf '%s %s pipeline=%s by=%s previous=%s\n' "$(date -u +%FT%TZ)" "$IMAGE_TAG" \
  "${CI_PIPELINE_ID:-manual}" "${GITLAB_USER_LOGIN:-$(id -un)}" "${PREV_TAG:-none}" >> "$DEPLOY_DIR/deployed.log"
log "done: $IMAGE_TAG is live on http://$PUBLISH (previous: ${PREV_TAG:-none}; backup: ${BACKUP:-none})"
