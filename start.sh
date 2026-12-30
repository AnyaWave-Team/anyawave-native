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
      anyawave.hifi_url_key)  set_default AW_HIFI_URL_KEY "$val" ;;
      anyawave.plugins)       set_default AW_PLUGINS "$val" ;;
      anyawave.log_lang)      set_default AW_LOG_LANG "$val" ;;
      anyawave.log_format)    set_default AW_LOG_FORMAT "$val" ;;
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
      audio.light)              set_default AW_LIGHT "$val" ;;
      audio.max)                set_default AW_MAX "$val" ;;
      audio.quality)            set_default AW_QUALITY "$val" ;;
      audio.bitrate)            set_default AW_BITRATE "$val" ;;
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
  CONFIG_FOUND=1
else
  CONFIG_FOUND=0
fi

# The language of the log (AW_LOG_LANG: en, th, es), as in aw-server.  say EN TH ES
LOG_LANG="${AW_LOG_LANG:-${LC_ALL:-${LC_MESSAGES:-${LANG:-en}}}}"
say() {
  case "$LOG_LANG" in
    [Tt][Hh]*|ไทย) printf '%s\n' "$2" ;;
    [Ee][Ss]*|[Ss][Pp][Aa]*) printf '%s\n' "$3" ;;
    *) printf '%s\n' "$1" ;;
  esac
}

if [ "$CONFIG_FOUND" -eq 1 ]; then
  say "[ OK ] Settings read from $CONFIG" "[ OK ] อ่านการตั้งค่าจาก $CONFIG แล้ว" "[ OK ] Ajustes leídos de $CONFIG"
else
  say "[WARN] No settings file at $CONFIG (using environment variables only)" "[WARN] ไม่เจอไฟล์ตั้งค่า $CONFIG (ใช้ตัวแปรแวดล้อมอย่างเดียว)" "[WARN] No hay archivo de ajustes en $CONFIG (solo se usan variables de entorno)"
fi

# ---------- first start: make a password for the user ----------
ensure_password() {
  if [ -n "${AW_PASSWORD_HASH:-}" ]; then
    return 0
  fi
  local pass out hash saved=0
  pass="$( set +o pipefail; LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom | head -c 32 )"
  out="$(printf '%s' "$pass" | "$BIN" --make-hash 2>&1 || true)"
  hash="$(printf '%s\n' "$out" | grep -o '\$argon2id\$[^[:space:]]*' | tail -n1 || true)"
  if [ "${#pass}" -lt 20 ] || [ -z "$hash" ]; then
    say "[FAIL] Could not make a password automatically:" "[FAIL] สร้างรหัสผ่านอัตโนมัติไม่สำเร็จ:" "[FAIL] No se pudo crear una contraseña automáticamente:" >&2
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
  say " FIRST START - a password was made for you" " เปิดครั้งแรก - สร้างรหัสผ่านให้คุณแล้ว" " PRIMER ARRANQUE - se creó una contraseña para ti"
  echo
  echo "   PASSWORD:  $pass"
  echo
  say " DO NOT SHARE IT. Your bot sends this password to connect." " ห้ามบอกใคร บอทของคุณใช้รหัสนี้เชื่อมต่อ" " NO LA COMPARTAS. Tu bot envía esta contraseña para conectarse."
  if [ "$saved" -eq 1 ]; then
    say " It is shown only this once (only its hash is saved in the file)." " แสดงครั้งนี้ครั้งเดียว (ในไฟล์เก็บแค่แฮช)" " Solo se muestra esta vez (en el archivo solo se guarda su hash)."
  else
    say " This place cannot save files, so a NEW password is made on every restart. To keep THIS one, set this environment variable now:" " ที่นี่บันทึกไฟล์ไม่ได้ จึงสร้างรหัสใหม่ทุกครั้งที่เปิด ถ้าจะใช้รหัสนี้ต่อ ให้ตั้งตัวแปรแวดล้อมนี้ตอนนี้เลย:" " Aquí no se pueden guardar archivos: cada reinicio crea una contraseña NUEVA. Para conservar ESTA, define ahora esta variable de entorno:"
    echo "   AW_PASSWORD_HASH='$hash'"
  fi
  echo "=============================================================="
  echo
}

ensure_password

if [ "${1:-}" = "--init" ]; then exit 0; fi

# In the container (Dockerfile.pack) only this script is root, to read the settings. The server does not need it.
if [ -n "${AW_RUN_AS:-}" ] && [ "$(id -u)" -eq 0 ]; then
  set_default AW_MATCH_FILE /var/lib/anyawave/aw-matches.json
  if [ -n "${AW_LOG_FILE:-}" ]; then
    { [ -e "$AW_LOG_FILE" ] || : > "$AW_LOG_FILE"; } && chown -h "$AW_RUN_AS" "$AW_LOG_FILE" || true
  fi
  exec setpriv --reuid "$AW_RUN_AS" --regid "$(id -g "$AW_RUN_AS")" --clear-groups --no-new-privs "$BIN" "$@"
fi
exec "$BIN" "$@"
