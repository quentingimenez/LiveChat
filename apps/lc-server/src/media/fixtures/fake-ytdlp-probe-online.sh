#!/bin/sh
# Test double of yt-dlp on a running live: a probe (--dump-single-json)
# prints the JSON of the live, a download says it skipped a live.
case "$*" in
  *--dump-single-json*) cat "$(dirname "$0")/live_probe_online.json" ;;
  *) echo "[lc-media] live_status=is_live" ;;
esac
