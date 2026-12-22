#!/bin/bash
# Record live InnerTube responses into tests/fixtures/innertube/.
# Re-run when YouTube changes its responses and a parser test starts failing.
set -euo pipefail
cd "$(dirname "$0")/.."
out=tests/fixtures/innertube
mkdir -p "$out"

VR_UA='com.google.android.apps.youtube.vr.pico/1.64.34 (Linux; U; Android 10; en_US; A8110 Build/5.13.7) gzip'
VR='{"client":{"clientName":"ANDROID_VR","clientVersion":"1.64.34","androidSdkVersion":29,"deviceMake":"Pico","deviceModel":"A8110","osName":"Android","osVersion":"10","hl":"en","gl":"US"}}'
REMIX='{"client":{"clientName":"WEB_REMIX","clientVersion":"1.20240724.00.00","hl":"en","gl":"US"}}'
API=https://youtubei.googleapis.com/youtubei/v1

post() { # url, body, extra curl args...
  local url=$1 body=$2
  shift 2
  curl -sS --compressed -X POST "$url" -H 'Content-Type: application/json' "$@" -d "$body"
}

post "$API/search?prettyPrint=false" "{\"context\":$VR,\"query\":\"never gonna give you up\",\"params\":\"EgIQAfABAQ==\"}" \
  -A "$VR_UA" > "$out/search.json"
post "https://music.youtube.com/youtubei/v1/search?prettyPrint=false" \
  "{\"context\":$REMIX,\"query\":\"never gonna give you up\",\"params\":\"Eg-KAQwIARAAGAAgACgAMABqChADEAQQCRAFEAo=\"}" \
  -H 'Referer: music.youtube.com' > "$out/music-search.json"
post "$API/browse?prettyPrint=false" "{\"context\":$VR,\"browseId\":\"VL${PLAYLIST:-PLMC9KNkIncKtPzgY-5rmhvj7fax8fdxoj}\"}" \
  -A "$VR_UA" > "$out/playlist.json"
# The second page of the playlist, from the first page's continuation token.
token=$(python3 -c 'import json,re,sys; print(re.search(r"\"continuation\":\"([^\"]+)\"", open(sys.argv[1]).read()).group(1))' "$out/playlist.json")
post "$API/browse?prettyPrint=false" "{\"context\":$VR,\"continuation\":\"$token\"}" -A "$VR_UA" > "$out/playlist-next.json"
# The player response holds stream URLs that carry this machine's IP address: blank it.
post "$API/player?prettyPrint=false" "{\"context\":$VR,\"videoId\":\"dQw4w9WgXcQ\",\"contentCheckOk\":true,\"racyCheckOk\":true}" \
  -A "$VR_UA" | sed -E 's/([?&]|\\u0026)ip=[0-9a-fA-F.:%]+/\1ip=0.0.0.0/g' > "$out/player.json"

# Swap the visitor token YouTube gave us for a dummy.
sed -i -E 's/("visitorData": *")[^"]+/\1dmlzaXRvcg/g' "$out"/*.json

wc -c "$out"/*.json
