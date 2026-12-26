#!/usr/bin/env bash
# AnyaWave launcher: reads application.yml, exports the settings as environment variables,
# makes a password on the very first start, then starts aw-server.
#   ./start.sh          normal start
#   ./start.sh --init   only make the password (if none yet) and exit
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
cd "$HERE"
CONFIG="${AW_CONFIG:-$HERE/application.yml}"

if [ -n "${AW_BIN:-}" ]; then BIN="$AW_BIN"
elif [ -x "$HERE/aw-server" ]; then BIN="$HERE/aw-server"
elif command -v aw-server >/dev/null 2>&1; then BIN="$(command -v aw-server)"
else
  echo "[FAIL] aw-server binary not found." >&2
  echo "       How to fix: run ./install.sh first." >&2
  exit 1
fi

# Real environment variables win over the file.
set_default() {
  if [ -z "${!1+x}" ]; then export "$1=$2"; fi
}

read -r -d '' AWK_PROG <<'AWK' || true
{ sub(/\r$/, "") }
/^[ \t]*(#.*)?$/ { next }
/^[^ \t#][^:]*:[ \t]*(#.*)?$/ { sec=$0; sub(/[ \t]*:.*/, "", sec); next }
/^[ \t]+[^ \t#][^:]*:/ {
  line=$0
  sub(/^[ \t]+/, "", line)
  key=line; sub(/[ \t]*:.*/, "", key)
  val=line; sub(/^[^:]*:[ \t]*/, "", val)
  if (substr(val,1,1)=="'") {
    val=substr(val,2); i=index(val,"'"); if (i>0) val=substr(val,1,i-1)
  } else if (substr(val,1,1)=="\"") {
    val=substr(val,2); i=index(val,"\""); if (i>0) val=substr(val,1,i-1)
  } else {
    sub(/[ \t]+#.*$/, "", val); sub(/[ \t]+$/, "", val)
  }
  print sec "." key "\t" val
}
AWK

if [ -f "$CONFIG" ]; then
  while IFS=$'\t' read -r key val; do
    [ -n "${val:-}" ] || continue
    case "$key" in
      server.port)            set_default PORT "$val" ;;
      anyawave.password_hash) set_default AW_PASSWORD_HASH "$val" ;;
      anyawave.pepper)        set_default AW_PEPPER "$val" ;;
      anyawave.hifi_max)      set_default AW_HIFI_MAX "$val" ;;
      anyawave.plugins)       set_default AW_PLUGINS "$val" ;;
      anyawave.apple_country) set_default AW_APPLE_COUNTRY "$val" ;;
      anyawave.auth_max_fails) set_default AW_AUTH_MAX_FAILS "$val" ;;
      anyawave.auth_lock_seconds) set_default AW_AUTH_LOCK_SECS "$val" ;;
      sources.mode)                  set_default AW_MODE "$val" ;;
      sources.soundcloud_mode)          set_default AW_SOUNDCLOUD_MODE "$val" ;;
      sources.soundcloud_client_id)     set_default AW_SOUNDCLOUD_CLIENT_ID "$val" ;;
      sources.soundcloud_client_secret) set_default AW_SOUNDCLOUD_CLIENT_SECRET "$val" ;;
      sources.spotify_mode)          set_default AW_SPOTIFY_MODE "$val" ;;
      sources.spotify_client_id)     set_default AW_SPOTIFY_CLIENT_ID "$val" ;;
      sources.spotify_client_secret) set_default AW_SPOTIFY_CLIENT_SECRET "$val" ;;
      sources.spotify_market)        set_default AW_SPOTIFY_MARKET "$val" ;;
      sources.spotify_max_tracks)    set_default AW_SPOTIFY_MAX_TRACKS "$val" ;;
      sources.youtube_mode)          set_default AW_YOUTUBE_MODE "$val" ;;
      sources.youtube_api_key)       set_default AW_YOUTUBE_API_KEY "$val" ;;
      sources.youtube_max_tracks)    set_default AW_YOUTUBE_MAX_TRACKS "$val" ;;
      sources.apple_mode)            set_default AW_APPLE_MODE "$val" ;;
      sources.apple_developer_token) set_default AW_APPLE_DEVELOPER_TOKEN "$val" ;;
      sources.apple_team_id)         set_default AW_APPLE_TEAM_ID "$val" ;;
      sources.apple_key_id)          set_default AW_APPLE_KEY_ID "$val" ;;
      sources.apple_private_key_file) set_default AW_APPLE_PRIVATE_KEY_FILE "$val" ;;
      sources.apple_max_tracks)      set_default AW_APPLE_MAX_TRACKS "$val" ;;
      audio.frame_ms)           set_default AW_FRAME_MS "$val" ;;
      audio.packet_ms)          set_default AW_PACKET_MS "$val" ;;
      audio.song_cache_mb)      set_default AW_SONG_CACHE_MB "$val" ;;
      audio.cpu_limit)          set_default AW_CPU_LIMIT "$val" ;;
      audio.ten_ms_boost)       set_default AW_10MS_BOOST "$val" ;;
      audio.ten_ms_passthrough) set_default AW_10MS_PASSTHROUGH "$val" ;;
      audio.ten_ms_lowdelay)    set_default AW_10MS_LOWDELAY "$val" ;;
      audio.five_ms_boost)       set_default AW_5MS_BOOST "$val" ;;
      audio.five_ms_passthrough) set_default AW_5MS_PASSTHROUGH "$val" ;;
      audio.five_ms_lowdelay)    set_default AW_5MS_LOWDELAY "$val" ;;
      env.*)                  set_default "${key#env.}" "$val" ;;
    esac
  done < <(awk "$AWK_PROG" "$CONFIG")
  echo "[ OK ] Config loaded: $CONFIG"
else
  echo "[WARN] Config file not found: $CONFIG (using environment variables only)"
fi

# ---------- first start: make a password for the user ----------
ensure_password() {
  if [ -n "${AW_PASSWORD_HASH:-}" ]; then
    echo "[ OK ] Password: already set"
    return 0
  fi
  local pass out hash saved=0
  pass="$( set +o pipefail; LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom | head -c 32 )"
  out="$(printf '%s' "$pass" | "$BIN" --make-hash 2>&1 || true)"
  hash="$(printf '%s\n' "$out" | grep -o '\$argon2id\$[^[:space:]]*' | tail -n1 || true)"
  if [ "${#pass}" -lt 20 ] || [ -z "$hash" ]; then
    echo "[FAIL] Could not make a password hash automatically:" >&2
    echo "$out" >&2
    return 1
  fi
  export AW_PASSWORD_HASH="$hash"

  # save only the hash into application.yml (when this place can keep files)
  if [ -f "$CONFIG" ] && [ -w "$CONFIG" ] && [ -w "$(dirname "$CONFIG")" ] && grep -q '^[[:space:]]*password_hash:' "$CONFIG"; then
    if H="$hash" awk '
      /^[ \t]*password_hash:/ { print "  password_hash: \047" ENVIRON["H"] "\047   # -> AW_PASSWORD_HASH (made on first start)"; next }
      { print }
    ' "$CONFIG" > "$CONFIG.tmp" && mv "$CONFIG.tmp" "$CONFIG"; then
      chmod 600 "$CONFIG" 2>/dev/null || true
      saved=1
    fi
  fi

  echo
  echo "=============================================================="
  echo " FIRST START - a password was made for you"
  echo
  echo "   PASSWORD:  $pass"
  echo
  echo " DO NOT SHARE IT. Your bot sends this password to connect."
  if [ "$saved" -eq 1 ]; then
    echo " It is shown only this once (only its hash is saved in the file)."
  else
    echo " This place cannot save files, so a NEW password is made on every"
    echo " restart. To keep THIS one, set this environment variable now:"
    echo "   AW_PASSWORD_HASH='$hash'"
  fi
  echo "=============================================================="
  echo
}

ensure_password

if [ "${1:-}" = "--init" ]; then exit 0; fi
exec "$BIN" "$@"
