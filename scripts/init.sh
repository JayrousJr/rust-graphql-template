#!/usr/bin/env bash
# Turns a fresh clone of this template into a project of its own:
#
#   ./scripts/init.sh my-shop        # asks before replacing the git history
#   ./scripts/init.sh my-shop -y     # no questions
#
# It renames the crate, binaries and database, writes .env with new secrets and
# free ports, gives Docker Compose its own project name so containers and
# volumes are never shared with another checkout, and starts a new git history.
set -euo pipefail

TEMPLATE=rust-graphql-template

usage() {
    echo "usage: $0 <project-name> [-y]" >&2
    echo "  project-name: lowercase letters, digits and dashes, starting with a letter" >&2
    exit 1
}

name=""
assume_yes=false
for arg in "$@"; do
    case "$arg" in
        -y | --yes) assume_yes=true ;;
        -h | --help) usage ;;
        -*) usage ;;
        *) [ -z "$name" ] && name="$arg" || usage ;;
    esac
done
[ -n "$name" ] || usage
[[ "$name" =~ ^[a-z][a-z0-9-]*$ ]] || usage
[ "$name" != "$TEMPLATE" ] || { echo "Pick a name other than $TEMPLATE." >&2; exit 1; }

cd "$(dirname "$0")/.."

if ! grep -q "^name = \"$TEMPLATE\"$" Cargo.toml; then
    echo "This project is already initialized (Cargo.toml no longer names $TEMPLATE)." >&2
    exit 1
fi

snake="${name//-/_}"
db="${snake}_db"

confirm() {
    $assume_yes && return 0
    local reply
    read -r -p "$1 [y/N] " reply
    [[ "$reply" =~ ^[Yy]$ ]]
}

port_in_use() {
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null
}

free_port() {
    local port=$1
    while port_in_use "$port"; do
        port=$((port + 1))
    done
    echo "$port"
}

secret() {
    head -c 48 /dev/urandom | od -An -tx1 | tr -d ' \n'
}

set_env() {
    local key=$1 value=$2 tmp
    tmp=$(mktemp)
    awk -v k="$key" -v v="$value" '
        index($0, k "=") == 1 { print k "=" v; found = 1; next }
        { print }
        END { if (!found) print k "=" v }
    ' .env >"$tmp"
    mv "$tmp" .env
}

# 1. Rename. contract/ is left alone: it points at the template's NestJS twin.
echo "Renaming $TEMPLATE to $name"
git ls-files -z -- . ':!contract' ':!scripts/init.sh' |
    xargs -0 grep -lZE 'rust[-_]graphql' |
    xargs -0 perl -pi -e "s{(?<!/)rust-graphql-template}{$name}g; s/rust_graphql_template/$snake/g; s/rust_graphql_db/$db/g"

# 2. Environment.
if [ -e .env ]; then
    echo ".env already exists, leaving it as it is"
else
    api_port=$(free_port 3005)
    pg_port=$(free_port 5432)
    redis_port=$(free_port 6379)
    cp .env.example .env
    set_env COMPOSE_PROJECT_NAME "$name"
    set_env PORT "$api_port"
    set_env APP_URL "http://localhost:$api_port"
    set_env GOOGLE_CALLBACK_URL "http://localhost:$api_port/api/auth/google/callback"
    set_env POSTGRES_PORT "$pg_port"
    set_env DATABASE_URL "postgresql://postgres:postgres@localhost:$pg_port/$db"
    set_env REDIS_PORT "$redis_port"
    set_env JWT_ACCESS_SECRET "$(secret)"
    set_env JWT_REFRESH_SECRET "$(secret)"
    echo "Wrote .env: API on $api_port, Postgres on $pg_port, Redis on $redis_port"
fi

# 3. Git history.
if [ -d .git ] && confirm "Remove the template's git history and start a new repository?"; then
    rm -rf .git
    git init -q -b main 2>/dev/null || git init -q
    git add -A
    if git commit -q -m "chore: start $name from $TEMPLATE"; then
        echo "Started a new git repository with one commit"
    else
        echo "Started a new git repository; the files are staged but not committed"
    fi
else
    echo "Kept the existing git history"
fi

cat <<EOF

Done. Next:
  docker compose up -d
  cargo run --bin seed
  cargo run
EOF
