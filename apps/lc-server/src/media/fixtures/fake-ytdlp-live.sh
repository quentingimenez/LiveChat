#!/bin/sh
# Test double of a yt-dlp live probe, run from a copy in a test folder:
# logs the probe; an "offline" file next to it means the live is over, a
# "broken" file a failed probe, else it prints "probe.json" (a running live).
dir="$(dirname "$0")"
echo probe >> "$dir/probes.log"
if [ -f "$dir/offline" ]; then
  echo "ERROR: [twitch:stream] somechannel: The channel is not currently live" >&2
  exit 1
fi
if [ -f "$dir/broken" ]; then
  echo "ERROR: Unable to download webpage: network unreachable" >&2
  exit 1
fi
cat "$dir/probe.json"
